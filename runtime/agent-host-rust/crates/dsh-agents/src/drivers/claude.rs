use super::*;
fn missing_session(text: &str) -> bool {
    let text = text.trim().to_ascii_lowercase();
    let message = text.strip_prefix("error:").unwrap_or(&text).trim_start();
    message.starts_with("session not found") || message.starts_with("no conversation found")
}

pub struct Claude {
    spec: Spec,
    id: String,
    started: bool,
}
impl Claude {
    pub fn new(spec: Spec) -> Self {
        Self {
            id: spec
                .resume
                .clone()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            started: spec.resume.is_some(),
            spec,
        }
    }
}
#[async_trait]
impl AgentDriver for Claude {
    fn id(&self) -> &str {
        &self.id
    }
    async fn turn(&mut self, input: Value, ctl: &mut Input, out: &Events) -> Reply {
        let mut first_resume = self.spec.resume.take().is_some();
        let mut spec = self.spec.clone();
        spec.args.extend(
            [
                "-p",
                "--verbose",
                "--include-partial-messages",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--permission-prompt-tool",
                "stdio",
                if self.started {
                    "--resume"
                } else {
                    "--session-id"
                },
                &self.id,
            ]
            .map(str::to_owned),
        );
        if let Some(mcp) = &spec.mcp {
            spec.args.extend([
                "--mcp-config".to_owned(),
                json!({"mcpServers":{"peers":{"command":mcp["command"],"args":mcp["args"]}}})
                    .to_string(),
            ])
        }
        if let Some(model) = input["model"].as_str() {
            spec.args.extend(["--model".to_owned(), model.to_owned()])
        }
        let mut p = if first_resume {
            Process::with_stderr(&spec, Stdio::piped())?
        } else {
            Process::spawn(&spec)?
        };
        // Some CLI versions exit before emitting a stream-json result. Keep only the diagnosis.
        let diagnostic = p.child.stderr.take().map(|stderr| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                let mut missing = false;
                while let Some(line) = lines.next_line().await? {
                    missing |= missing_session(&line);
                }
                io::Result::Ok(missing)
            })
        });
        let mut content = vec![json!({"type":"text","text":input["text"]})];
        for i in input["images"].as_array().into_iter().flatten() {
            content.push(json!({"type":"image","source":{"type":"base64","media_type":i["mediaType"],"data":i["base64"]}}))
        }
        p.send(json!({"type":"user","message":{"role":"user","content":content}}))
            .await?;
        emit(out, json!({"type":"driver.accepted"}));
        self.started = true;
        let mut pending = std::collections::HashMap::<String, Value>::new();
        let mut streamed = false;
        loop {
            tokio::select! {
                cmd = ctl.recv() => {
                    match cmd {
                        Some(Control::Answer(id, d)) => {
                            let action = if d["kind"] == "reject" {
                                json!({"behavior":"deny","message":"rejected"})
                            } else {
                                json!({"behavior":"allow","updatedInput":pending.remove(&id)})
                            };
                            p.send(json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":action}})).await?
                        }
                        _ => {
                            terminate(&mut p.child).await?;
                            return Ok("cancelled".into());
                        }
                    }
                },
                row = p.read_optional() => {
                    let Some(m) = row? else {
                        if first_resume && let Some(status) = diagnostic && status.await.map_err(failed)?? {
                            return Err(crate::err("dead-session", "No conversation found"));
                        }
                        return Err(failed("agent stdout closed"));
                    };
                    if matches!(s(&m, "type"), "assistant" | "control_request" | "stream_event") {
                        first_resume = false;
                    }
                    match s(&m, "type") {
                        "control_request" => {
                            pending
                                .insert(s(&m, "request_id").into(), m["request"]["input"].clone());
                            permission(out, &m["request_id"], &m["request"])
                        }
                        "stream_event" => {
                            let d = &m["event"]["delta"];
                            match s(d, "type") {
                                "text_delta" => {
                                    streamed = true;
                                    delta(out, "text", s(d, "text"))
                                }
                                "thinking_delta" => delta(out, "reasoning", s(d, "thinking")),
                                _ => {}
                            }
                        }
                        "assistant" | "user" => {
                            for block in m["message"]["content"].as_array().into_iter().flatten() {
                                match s(block, "type") {
                                    "text" if !streamed => delta(out, "text", s(block, "text")),
                                    "tool_use" => emit(
                                        out,
                                        json!({"type":"tool.call","callId":block["id"],"name":block["name"],"argsJson":block["input"].to_string()}),
                                    ),
                                    "tool_result" => emit(
                                        out,
                                        json!({"type":"tool.result","callId":block["tool_use_id"],"text":block["content"]}),
                                    ),
                                    _ => {}
                                }
                            }
                        }
                        "result" => {
                            return if m["is_error"] == true {
                                if first_resume && (missing_session(s(&m, "result")) || m["errors"].as_array().is_some_and(|errors| {
                                    errors.iter().filter_map(Value::as_str).any(missing_session)
                                })) {
                                    Err(crate::err("dead-session", "Claude resume session not found"))
                                } else {
                                    Err(failed(&m["result"]))
                                }
                            } else {
                                Ok("completed".into())
                            };
                        }
                        _ => {}
                    }
                },
            }
        }
    }
}

use super::*;
pub struct Acp {
    spec: Spec,
    session: String,
    process: Option<Process>,
    number: u64,
}
impl Acp {
    pub async fn open(spec: Spec) -> Result<Self, crate::ChannelError> {
        let mut p = Process::spawn(&spec)?;
        p.rpc(1,"initialize",json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"dsh-go","version":"1"}})).await?;
        let mut params = json!({"cwd":spec.cwd,"mcpServers":spec.mcp.iter().collect::<Vec<_>>()});
        let session = if let Some(id) = &spec.resume {
            params["sessionId"] = id.clone().into();
            p.rpc(2, "session/load", params).await?;
            id.clone()
        } else {
            p.rpc(2, "session/new", params).await?["sessionId"]
                .as_str()
                .ok_or_else(|| failed("missing ACP sessionId"))?
                .to_owned()
        };
        Ok(Self {
            spec,
            session,
            process: Some(p),
            number: 2,
        })
    }
}
#[async_trait]
impl AgentDriver for Acp {
    async fn shutdown(&mut self) -> io::Result<()> {
        if let Some(mut p) = self.process.take() {
            terminate(&mut p.child).await?
        }
        Ok(())
    }
    fn id(&self) -> &str {
        &self.session
    }
    async fn turn(&mut self, input: Value, ctl: &mut Input, out: &Events) -> Reply {
        if self.process.is_none() {
            self.spec.resume = None;
            *self = Self::open(self.spec.clone()).await?
        }
        let p = self.process.as_mut().expect("started ACP process");
        for (key, method, param) in [
            ("model", "session/set_model", "modelId"),
            ("mode", "session/set_mode", "modeId"),
        ] {
            if let Some(value) = input[key]
                .as_str()
                .filter(|s| !s.is_empty() && *s != "default")
            {
                self.number += 1;
                p.rpc(
                    self.number,
                    method,
                    json!({"sessionId":self.session,(param):value}),
                )
                .await?;
            }
        }
        self.number += 1;
        let mut prompt = vec![json!({"type":"text","text":input["text"]})];
        for i in input["images"].as_array().into_iter().flatten() {
            prompt.push(json!({"type":"image","mimeType":i["mediaType"],"data":i["base64"]}))
        }
        p.send(json!({"jsonrpc":"2.0","method":"session/prompt","id":self.number,"params":{"sessionId":self.session,"prompt":prompt}})).await?;
        emit(out, json!({"type":"driver.accepted"}));
        let mut requests = std::collections::HashMap::new();
        let mut deadline = None;
        loop {
            tokio::select! {
                _ = async{if let Some(at) = deadline{tokio::time::sleep_until(at).await}else{std::future::pending::<()>().await}} => {
                    terminate(&mut p.child).await?;
                    self.process = None;
                    return Ok("cancelled".into());
                },
                cmd = ctl.recv() => {
                    match cmd {
                        Some(Control::Answer(id, d)) => {
                            if let Some((rpc, opts)) = requests.remove(&id) {
                                let options: &Value = &opts;
                                let option = options.as_array().into_iter().flatten().find(|o| {
                                    match s(&d, "kind") {
                                        "allow-once" => o["kind"] == "allow_once",
                                        "allow-always" => {
                                            o["kind"] == "allow_always"
                                                && (d["optionId"].is_null()
                                                    || d["optionId"] == o["optionId"])
                                        }
                                        _ => false,
                                    }
                                });
                                let outcome = option.map_or(
                                    json!({"outcome":"cancelled"}),
                                    |o| json!({"outcome":"selected","optionId":o["optionId"]}),
                                );
                                p.send(
                                    json!({"jsonrpc":"2.0","id":rpc,"result":{"outcome":outcome}}),
                                )
                                .await?
                            }
                        }
                        Some(Control::Cancel) => {
                            let end = tokio::time::Instant::now() + Duration::from_secs(2);
                            deadline = Some(end);
                            let send=p.send(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}));
                            if let Ok(sent)=tokio::time::timeout_at(end,send).await {sent?}
                        }
                        _ => {
                            terminate(&mut p.child).await?;
                            return Ok("cancelled".into());
                        }
                    }
                },
                row = p.read() => {
                    let row = row?;
                    let params = &row["params"];
                    match s(&row, "method") {
                        "session/request_permission" => {
                            let id = &row["id"];
                            requests.insert(id_string(id), (id.clone(), params["options"].clone()));
                            permission(out, id, params)
                        }
                        "session/update" => {
                            let u = &params["update"];
                            match s(u, "sessionUpdate") {
                                "agent_message_chunk" => {
                                    delta(out, "text", s(&u["content"], "text"))
                                }
                                "agent_thought_chunk" => {
                                    delta(out, "reasoning", s(&u["content"], "text"))
                                }
                                "tool_call" => emit(
                                    out,
                                    json!({"type":"tool.call","callId":u["toolCallId"],"name":u["title"],"argsJson":u["rawInput"].to_string()}),
                                ),
                                "tool_call_update" => emit(
                                    out,
                                    json!({"type":if matches!(s(u,"status"),"completed"|"failed"){"tool.result"}else{"tool.output"},"callId":u["toolCallId"],"text":u["content"].to_string(),"status":u["status"]}),
                                ),
                                _ => {}
                            }
                        }
                        _ if row["id"] == self.number => {
                            let r = result(row)?;
                            return Ok(if r["stopReason"] == "cancelled" {
                                "cancelled"
                            } else {
                                "completed"
                            }
                            .into());
                        }
                        _ => {}
                    }
                },
            }
        }
    }
}

//! Wire conversions use a common ordered conversation and a common set of output parts.
use crate::{ChannelError, Reply, bad, err, s, uid};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Anthropic,
    OpenAi,
    Responses,
    Gemini,
}
use Protocol::{Anthropic as A, Gemini as G, OpenAi as C, Responses as R};
impl Protocol {
    pub const ALL: [Self; 4] = [A, C, R, G];
    pub fn name(self) -> &'static str {
        match self {
            A => "anthropic",
            C => "openai",
            R => "responses",
            G => "gemini",
        }
    }
    pub fn parse(name: &str) -> Result<Self, ChannelError> {
        Self::ALL
            .into_iter()
            .find(|p| p.name() == name)
            .ok_or_else(|| bad("protocol must be one of anthropic, openai, responses, gemini"))
    }
    pub fn error(self, status: u16, code: &str, msg: &str) -> Value {
        match self {
            A => json!({"type":"error","error":{"type":code,"message":msg}}),
            G => json!({"error":{"code":status,"status":code,"message":msg}}),
            _ => json!({"error":{"type":code,"code":code,"message":msg}}),
        }
    }
}
fn id(prefix: &str) -> String {
    format!("{prefix}_{}", uid())
}
fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn first<'a>(v: &'a Value, keys: &[&str]) -> &'a Value {
    keys.iter()
        .find_map(|k| v.get(k).filter(|x| !x.is_null()))
        .unwrap_or(&Value::Null)
}
fn string(v: &Value) -> String {
    match v {
        Value::String(t) => t.clone(),
        Value::Null => String::new(),
        Value::Array(a) => a
            .iter()
            .map(|x| string(first(x, &["text", "content"])))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => v.to_string(),
    }
}
fn set(v: &mut Value, k: &str, x: &Value) {
    if !x.is_null() {
        v[k] = x.clone()
    }
}
fn args(t: &str) -> Value {
    serde_json::from_str(t)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn estimate_anthropic_input_tokens(body: &Value) -> usize {
    let raw = json!({
        "system":body["system"], "messages":arr(&body["messages"]), "tools":arr(&body["tools"])
    })
    .to_string();
    raw.encode_utf16()
        .map(|c| if c < 128 { 3usize } else { 8 })
        .sum::<usize>()
        .div_ceil(12)
        .max(1)
}
pub fn sanitize_gemini_schema(v: &Value) -> Value {
    let Some(obj) = v.as_object() else {
        return json!({"type":"object","properties":{}});
    };
    let mut out = json!({});
    for (key, x) in obj {
        match key.as_str() {
            "$schema"
            | "$id"
            | "$comment"
            | "$defs"
            | "definitions"
            | "additionalProperties"
            | "default"
            | "examples"
            | "exclusiveMinimum"
            | "exclusiveMaximum"
            | "propertyNames"
            | "patternProperties"
            | "minProperties"
            | "maxProperties"
            | "uniqueItems"
            | "contentMediaType"
            | "contentEncoding" => (),
            "const" => {
                if v.get("enum").is_none() {
                    out["enum"] = json!([x])
                }
            }
            "type" if x.is_array() => {
                out[key] = arr(x)
                    .iter()
                    .find(|t| *t != "null")
                    .cloned()
                    .unwrap_or("string".into());
                if arr(x).contains(&json!("null")) {
                    out["nullable"] = true.into()
                }
            }
            "items" => out[key] = sanitize_gemini_schema(x.get(0).unwrap_or(x)),
            "properties" => {
                out[key] = json!({});
                if let Some(fields) = x.as_object() {
                    for (k, p) in fields {
                        out[key][k] = sanitize_gemini_schema(p)
                    }
                }
            }
            "oneOf" | "anyOf" | "allOf" => {
                let variants: Vec<_> = arr(x)
                    .iter()
                    .filter(|t| t["type"] != "null")
                    .map(sanitize_gemini_schema)
                    .collect();
                if variants.len() == 1 && arr(x).len() > 1 {
                    if let Some(fields) = variants[0].as_object() {
                        for (k, p) in fields {
                            out[k] = p.clone()
                        }
                    }
                    out["nullable"] = true.into()
                } else {
                    out[key] = variants.into()
                }
            }
            "required" if v["properties"].is_object() => {
                let names: Vec<_> = arr(x)
                    .iter()
                    .filter(|n| n.as_str().is_some_and(|k| v["properties"].get(k).is_some()))
                    .collect();
                if !names.is_empty() {
                    out[key] = json!(names)
                }
            }
            _ => out[key] = x.clone(),
        }
    }
    if out["properties"].is_object() && out["type"].is_null() {
        out["type"] = "object".into()
    }
    out
}

// Histories are scoped to a loopback route, not shared between agents.
#[derive(Default, Clone)]
pub(crate) struct History(Arc<Mutex<VecDeque<(String, Value)>>>);
impl History {
    fn get(&self, k: &str) -> Option<Value> {
        let mut cache = self.0.lock().expect("history lock");
        let pos = cache.iter().position(|(key, _)| key == k)?;
        let entry = cache.remove(pos)?;
        let v = entry.1.clone();
        cache.push_back(entry);
        Some(v)
    }
    fn put(&self, k: String, v: Value) {
        let mut cache = self.0.lock().expect("history lock");
        cache.retain(|(key, _)| *key != k);
        if cache.len() >= 500 {
            cache.pop_front();
        }
        cache.push_back((k, v))
    }
    pub(crate) fn expand(&self, b: &Value) -> Reply {
        let mut body = b.clone();
        let mut input = Vec::new();
        if let Some(prev) = b["previous_response_id"].as_str() {
            let old = self.get(prev).ok_or_else(|| {
                err(
                    "previous_response_not_found",
                    format!("previous_response_id \"{prev}\" not found in gateway history"),
                )
            })?;
            input.extend_from_slice(arr(&old["input"]));
            if b["instructions"].is_null() {
                body["instructions"] = old["instructions"].clone();
            }
        }
        if b["input"].is_string() {
            input.push(json!({"role":"user","content":b["input"]}))
        } else {
            input.extend_from_slice(arr(&b["input"]))
        }
        body["input"] = input.into();
        Ok(body)
    }
    pub(crate) fn remember(&self, request: &Value, reply: &Value) {
        if let Some(key) = reply["id"].as_str() {
            let mut input = arr(&request["input"]).to_vec();
            input.extend_from_slice(arr(&reply["output"]));
            self.put(
                key.into(),
                json!({"instructions":request["instructions"],"input":input}),
            )
        }
    }
}
#[derive(Default, Clone)]
struct Call {
    id: String,
    name: String,
    arguments: String,
    signature: String,
}
impl Call {
    fn read(v: &Value, signature: &str) -> Self {
        let f = v.get("function").unwrap_or(v);
        let raw = first(f, &["arguments", "input", "args"]);
        let mut call = Self {
            id: string(first(v, &["call_id", "id"])),
            name: s(f, "name").into(),
            arguments: if raw.is_null() {
                String::new()
            } else {
                string(raw)
            },
            signature: signature.into(),
        };
        if call.id.is_empty() {
            call.id = id("call")
        }
        call
    }
    fn encode(&self, p: Protocol) -> Value {
        let name = &self.name;
        let key = &self.id;
        let a = if self.arguments.is_empty() {
            "{}"
        } else {
            &self.arguments
        };
        match p {
            A => json!({"type":"tool_use","id":key,"name":name,"input":args(a)}),
            C => json!({"type":"function","id":key,"function":{"name":name,"arguments":a}}),
            R => json!({"type":"function_call","call_id":key,"name":name,"arguments":a}),
            G => {
                let mut x = json!({"functionCall":{"id":key,"name":name,"args":args(a)}});
                if !self.signature.is_empty() {
                    x["thoughtSignature"] = self.signature.clone().into()
                }
                x
            }
        }
    }
}
enum Part {
    Text(String),
    Image(String, String),
    Think(String, String),
    Tool(Call),
    Result(String, String, String, bool),
}
fn parse_parts(v: &Value) -> Vec<Part> {
    let mut out = vec![];
    if let Some(t) = v.as_str() {
        out.push(Part::Text(t.into()))
    }
    for b in arr(v) {
        if let Some(text) = b.as_str() {
            out.push(Part::Text(text.to_owned()));
            continue;
        }
        let sig = string(first(
            b,
            &["signature", "thoughtSignature", "thought_signature"],
        ));
        let inline = first(
            b,
            &[
                "inlineData",
                "inline_data",
                "fileData",
                "file_data",
                "source",
            ],
        );
        let fc = first(b, &["functionCall", "function_call"]);
        let fr = first(b, &["functionResponse", "function_response"]);
        let part = match s(b, "type") {
            "tool_use" | "function_call" => Part::Tool(Call::read(b, &sig)),
            "tool_result" | "function_call_output" => Part::Result(
                string(first(b, &["tool_use_id", "call_id"])),
                s(b, "name").into(),
                string(first(b, &["content", "output"])),
                b["is_error"] == true,
            ),
            "thinking" | "reasoning" => Part::Think(
                string(first(b, &["thinking", "summary", "content", "text"])),
                sig,
            ),
            _ if fc.is_object() => Part::Tool(Call::read(fc, &sig)),
            _ if fr.is_object() => {
                let r = &fr["response"];
                Part::Result(
                    s(fr, "id").into(),
                    s(fr, "name").into(),
                    string(r.get("result").or_else(|| r.get("error")).unwrap_or(r)),
                    r.get("error").is_some(),
                )
            }
            _ if inline.is_object() => {
                let mime = string(first(inline, &["media_type", "mimeType", "mime_type"]));
                let url = if let Some(data) = inline["data"].as_str() {
                    format!("data:{mime};base64,{data}")
                } else {
                    string(first(inline, &["url", "fileUri", "file_uri"]))
                };
                Part::Image(url, mime)
            }
            "image_url" | "input_image" => {
                let url = &b["image_url"];
                Part::Image(string(url.get("url").unwrap_or(url)), String::new())
            }
            _ if b["thought"] == true => Part::Think(s(b, "text").into(), sig),
            _ if b["text"].is_string() => Part::Text(s(b, "text").into()),
            _ => continue,
        };
        out.push(part)
    }
    out
}
fn thought_part(text: &str, signature: &str) -> Value {
    let mut part = json!({"text":text,"thought":true});
    if !signature.is_empty() {
        part["thoughtSignature"] = signature.into()
    }
    part
}
fn image(p: Protocol, url: &str, mime: &str) -> Value {
    let data = url
        .strip_prefix("data:")
        .and_then(|u| u.split_once(";base64,"));
    match p {
        A => {
            json!({"type":"image","source":match data{Some((m,d))=>json!({"type":"base64","media_type":m,"data":d}),None=>json!({"type":"url","url":url})}})
        }
        C => json!({"type":"image_url","image_url":{"url":url}}),
        R => json!({"type":"input_image","image_url":url}),
        G => match data {
            Some((m, d)) => json!({"inlineData":{"mimeType":m,"data":d}}),
            None => {
                json!({"fileData":{"fileUri":url,"mimeType":if mime.is_empty(){"image/png"}else{mime}}})
            }
        },
    }
}
#[derive(Default)]
struct Conversation {
    system: Vec<String>,
    messages: Vec<(bool, Vec<Part>)>,
}
impl Conversation {
    fn read(p: Protocol, b: &Value) -> Result<Self, ChannelError> {
        let mut conv = Self::default();
        let system = match p {
            A => &b["system"],
            G => &first(b, &["systemInstruction", "system_instruction"])["parts"],
            R => &b["instructions"],
            C => &Value::Null,
        };
        if !system.is_null() {
            conv.system.push(string(system))
        }
        let items = match p {
            G => &b["contents"],
            R => &b["input"],
            _ => &b["messages"],
        };
        if p == R && items.is_string() {
            conv.messages.push((false, parse_parts(items)));
            return Ok(conv);
        }
        if !items.is_array() {
            return Err(bad("expected a message array"));
        }
        let mut names = BTreeMap::new();
        let mut last = BTreeMap::new();
        for msg in arr(items) {
            let role = s(msg, "role");
            let content = first(msg, &["content", "parts"]);
            if matches!(role, "system" | "developer") {
                conv.system.push(string(content));
                continue;
            }
            let assistant = matches!(role, "assistant" | "model")
                || matches!(s(msg, "type"), "function_call" | "reasoning");
            let mut parts = if role == "tool" {
                vec![Part::Result(
                    s(msg, "tool_call_id").into(),
                    s(msg, "name").into(),
                    string(content),
                    false,
                )]
            } else if p == R && role.is_empty() && s(msg, "type") != "message" {
                parse_parts(&json!([msg]))
            } else {
                parse_parts(content)
            };
            if let Some(reason) = msg["reasoning_content"].as_str() {
                parts.insert(0, Part::Think(reason.into(), String::new()))
            }
            for t in arr(&msg["tool_calls"]) {
                parts.push(Part::Tool(Call::read(t, "")))
            }
            for part in &mut parts {
                match part {
                    Part::Tool(t) => {
                        names.insert(t.id.clone(), t.name.clone());
                        last.insert(t.name.clone(), t.id.clone());
                    }
                    Part::Result(key, name, _, _) => {
                        if name.is_empty() {
                            *name = names.get(key).cloned().unwrap_or_else(|| "tool".into())
                        }
                        if key.is_empty() {
                            *key = last.get(name).cloned().unwrap_or_else(|| id("call"))
                        }
                    }
                    _ => (),
                }
            }
            if parts.is_empty() {
                continue;
            }
            if let Some((r, prev)) = conv.messages.last_mut()
                && *r == assistant
            {
                prev.extend(parts)
            } else {
                conv.messages.push((assistant, parts))
            }
        }
        Ok(conv)
    }
    fn encode(self, p: Protocol, history: &History) -> Value {
        let mut b = json!({});
        let mut msgs = Vec::new();
        let sys = self.system.join("\n\n");
        if !sys.is_empty() {
            match p {
                A => b["system"] = sys.into(),
                R => b["instructions"] = sys.into(),
                G => b["systemInstruction"] = json!({"parts":[{"text":sys}]}),
                C => msgs.push(json!({"role":"system","content":sys})),
            }
        }
        for (assistant, parts) in self.messages {
            let role = if assistant { "assistant" } else { "user" };
            let mut blocks = vec![];
            let mut tools = vec![];
            let mut images = false;
            for part in parts {
                match part {
                    Part::Text(t) => {
                        let ty = if p != R {
                            "text"
                        } else if assistant {
                            "output_text"
                        } else {
                            "input_text"
                        };
                        blocks.push(if p == G {
                            json!({"text":t})
                        } else {
                            json!({"type":ty,"text":t})
                        });
                    }
                    Part::Image(url, mime) => {
                        images = true;
                        blocks.push(image(p, &url, &mime));
                    }
                    // Provider-bound thinking history is not portable; translate the budget instead.
                    Part::Think(..) => (),
                    Part::Tool(mut t) => {
                        if p == G
                            && t.signature.is_empty()
                            && let Some(v) = history.get(&format!("sig:{}", t.id))
                        {
                            t.signature = string(&v);
                        }
                        if matches!(p, C | R) {
                            tools.push(t.encode(p))
                        } else {
                            blocks.push(t.encode(p))
                        }
                    }
                    Part::Result(key, name, text, error) => {
                        let result = if error {
                            format!("[Error] {text}")
                        } else {
                            text.clone()
                        };
                        match p {
                            A => {
                                let mut v =
                                    json!({"type":"tool_result","tool_use_id":key,"content":text});
                                if error {
                                    v["is_error"] = true.into()
                                }
                                blocks.push(v);
                            }
                            C => msgs
                                .push(json!({"role":"tool","tool_call_id":key,"content":result})),
                            R => msgs.push(json!({
                                "type":"function_call_output","call_id":key,"output":result
                            })),
                            G => {
                                let response = json!({(if error {"error"}else{"result"}):text});
                                blocks.push(json!({"functionResponse":{"id":key,"name":name,"response":response}}));
                            }
                        }
                    }
                }
            }
            match p {
                A => {
                    blocks.sort_by_key(|x| x["type"] != "tool_result");
                    if !blocks.is_empty() {
                        msgs.push(json!({"role":role,"content":blocks}))
                    }
                }
                G => {
                    if !blocks.is_empty() {
                        msgs.push(json!({"role":if assistant{"model"}else{"user"},"parts":blocks}))
                    }
                }
                R => {
                    if !blocks.is_empty() {
                        msgs.push(json!({"role":role,"content":blocks}))
                    }
                    msgs.extend(tools)
                }
                C => {
                    if blocks.is_empty() && tools.is_empty() {
                        continue;
                    }
                    let mut entry = json!({"role":role,"content":null});
                    if images {
                        entry["content"] = blocks.into()
                    } else if !blocks.is_empty() {
                        entry["content"] = blocks
                            .iter()
                            .map(|x| s(x, "text"))
                            .collect::<Vec<_>>()
                            .join(if assistant { "" } else { "\n" })
                            .into()
                    }
                    if !tools.is_empty() {
                        entry["tool_calls"] = tools.into()
                    }
                    msgs.push(entry)
                }
            }
        }
        b[match p {
            G => "contents",
            R => "input",
            _ => "messages",
        }] = msgs.into();
        b
    }
}
fn tools(from: Protocol, to: Protocol, b: &Value, out: &mut Value) {
    let mut defs = vec![];
    for tool in arr(&b["tools"]) {
        let decl = if from == G {
            arr(first(
                tool,
                &["functionDeclarations", "function_declarations"],
            ))
        } else {
            std::slice::from_ref(tool)
        };
        for raw in decl {
            if (matches!(from, R | C) && raw["type"] != "function")
                || (from == A && !raw["input_schema"].is_object())
            {
                continue;
            }
            let t = raw.get("function").unwrap_or(raw);
            let name = s(t, "name");
            if name.is_empty() {
                continue;
            }
            let params = first(t, &["parameters", "input_schema", "parametersJsonSchema"]);
            let mut f = json!({"name":name});
            set(&mut f, "description", &t["description"]);
            f[if to == A {
                "input_schema"
            } else {
                "parameters"
            }] = if to == G {
                sanitize_gemini_schema(params)
            } else if params.is_object() {
                params.clone()
            } else {
                json!({"type":"object","properties":{}})
            };
            defs.push(match to {
                C => json!({"type":"function","function":f}),
                R => {
                    f["type"] = "function".into();
                    f
                }
                _ => f,
            })
        }
    }
    if !defs.is_empty() {
        out["tools"] = if to == G {
            json!([{"functionDeclarations":defs}])
        } else {
            defs.into()
        }
    }
    let choice = if from == G {
        &b["toolConfig"]["functionCallingConfig"]
    } else {
        &b["tool_choice"]
    };
    let mut mode = choice
        .as_str()
        .unwrap_or_else(|| first(choice, &["type", "mode"]).as_str().unwrap_or(""))
        .to_ascii_lowercase();
    let name = choice["function"]["name"]
        .as_str()
        .or_else(|| choice["name"].as_str())
        .or_else(|| choice["allowedFunctionNames"][0].as_str());
    let parallel = b["parallel_tool_calls"]
        .as_bool()
        .or_else(|| choice["disable_parallel_tool_use"].as_bool().map(|v| !v));
    if mode == "any" {
        mode = "required".into()
    }
    if parallel == Some(false) && mode.is_empty() && out["tools"].is_array() {
        mode = "auto".into()
    }
    if matches!(to, C | R)
        && let Some(par) = parallel
    {
        out["parallel_tool_calls"] = par.into()
    }
    if mode.is_empty() {
        return;
    }
    match to {
        C | R => {
            out["tool_choice"] = match name {
                None => mode.into(),
                Some(n) if to == C => json!({"type":"function","function":{"name":n}}),
                Some(n) => json!({"type":"function","name":n}),
            }
        }
        A => {
            let mut tc = if let Some(n) = name {
                json!({"type":"tool","name":n})
            } else {
                json!({"type":if mode=="required"{"any"}else{&mode}})
            };
            if parallel == Some(false) && mode != "none" {
                tc["disable_parallel_tool_use"] = true.into()
            }
            out["tool_choice"] = tc
        }
        G => {
            let mut cfg = json!({"mode":if name.is_some()||mode=="required"{"ANY".to_owned()}else{mode.to_uppercase()}});
            if let Some(n) = name {
                cfg["allowedFunctionNames"] = json!([n])
            }
            out["toolConfig"] = json!({"functionCallingConfig":cfg})
        }
    }
}
pub fn translate_request(
    from: Protocol,
    to: Protocol,
    body: &Value,
    model: &str,
    stream: bool,
) -> Reply {
    let h = History::default();
    if from == R && to != R {
        encode_request(from, to, &h.expand(body)?, model, stream, &h)
    } else {
        encode_request(from, to, body, model, stream, &h)
    }
}
pub(crate) fn encode_request(
    from: Protocol,
    to: Protocol,
    b: &Value,
    model: &str,
    stream: bool,
    history: &History,
) -> Reply {
    if !b.is_object() {
        return Err(bad("expected a JSON object"));
    }
    if from == to {
        let mut out = b.clone();
        if to != G && !model.is_empty() {
            out["model"] = model.into()
        }
        return Ok(out);
    }
    let mut out = Conversation::read(from, b)?.encode(to, history);
    tools(from, to, b, &mut out);
    if to != G {
        out["model"] = model.into();
        out["stream"] = stream.into()
    }
    if to == C && stream {
        out["stream_options"] = json!({"include_usage":true})
    }
    let cfg = if from == G {
        first(b, &["generationConfig", "generation_config"])
    } else {
        b
    };
    let limit = first(
        cfg,
        &[
            "max_tokens",
            "max_completion_tokens",
            "max_output_tokens",
            "maxOutputTokens",
        ],
    );
    let top = first(cfg, &["top_p", "topP"]);
    let stops = first(cfg, &["stop", "stop_sequences", "stopSequences"]);
    let stops = if stops.is_string() {
        json!([stops])
    } else {
        stops.clone()
    };
    let budget = cfg["thinkingConfig"]["thinkingBudget"]
        .as_u64()
        .or_else(|| b["thinking"]["budget_tokens"].as_u64());
    let effort = b["reasoning"]["effort"]
        .as_str()
        .or_else(|| b["reasoning_effort"].as_str())
        .or_else(|| b["output_config"]["effort"].as_str());
    let thinking = budget.is_some_and(|n| n > 0)
        || effort.is_some_and(|t| t != "none")
        || matches!(s(&b["thinking"], "type"), "enabled" | "adaptive");
    let budget = budget.unwrap_or(match effort {
        Some("minimal" | "low") => 2048,
        Some("high" | "xhigh") => 16384,
        _ => 8192,
    });
    let effort = effort.unwrap_or(match budget {
        0..=4096 => "low",
        4097..=12288 => "medium",
        _ => "high",
    });
    let mut params = json!({});
    if to != A || !thinking {
        set(&mut params, "temperature", &cfg["temperature"]);
        set(&mut params, if to == G { "topP" } else { "top_p" }, top)
    }
    match to {
        A => {
            let mut max = limit.as_u64().unwrap_or(8192);
            if thinking {
                let budget = budget.max(1024);
                if max <= budget {
                    max = budget.saturating_add(4096)
                }
                params["thinking"] = json!({"type":"enabled","budget_tokens":budget})
            }
            params["max_tokens"] = max.into();
            set(&mut params, "stop_sequences", &stops)
        }
        C => {
            set(&mut params, "max_completion_tokens", limit);
            set(&mut params, "stop", &stops);
        }
        R => {
            set(&mut params, "max_output_tokens", limit);
            if thinking {
                params["reasoning"] = json!({"effort":effort})
            }
        }
        G => {
            set(&mut params, "maxOutputTokens", limit);
            set(&mut params, "stopSequences", &stops);
            if thinking {
                params["thinkingConfig"] = json!({"thinkingBudget":budget,"includeThoughts":true})
            }
        }
    }
    if to == G {
        if params != json!({}) {
            out["generationConfig"] = params
        }
    } else if let (Some(dst), Value::Object(fields)) = (out.as_object_mut(), params) {
        dst.extend(fields)
    }
    Ok(out)
}

#[derive(Default)]
struct Usage {
    input: u64,
    output: u64,
    cached: u64,
    reasoning: u64,
}
impl Usage {
    fn merge(&mut self, u: &Value) {
        for (dst, src) in [
            (
                &mut self.input,
                first(u, &["input_tokens", "prompt_tokens", "promptTokenCount"]),
            ),
            (
                &mut self.output,
                first(
                    u,
                    &["output_tokens", "completion_tokens", "candidatesTokenCount"],
                ),
            ),
            (
                &mut self.cached,
                first(u, &["cache_read_input_tokens", "cachedContentTokenCount"]),
            ),
            (&mut self.reasoning, &u["thoughtsTokenCount"]),
        ] {
            if let Some(n) = src.as_u64() {
                *dst = n
            }
        }
        if let Some(n) =
            first(u, &["prompt_tokens_details", "input_tokens_details"])["cached_tokens"].as_u64()
        {
            self.cached = n
        }
        if let Some(n) =
            first(u, &["completion_tokens_details", "output_tokens_details"])["reasoning_tokens"]
                .as_u64()
        {
            self.reasoning = n
        }
    }
    fn encode(&self, p: Protocol) -> Value {
        let total = self.input.saturating_add(self.output);
        match p {
            A => {
                json!({"input_tokens":self.input,"output_tokens":self.output,"cache_read_input_tokens":self.cached,"cache_creation_input_tokens":0})
            }
            C => {
                json!({"prompt_tokens":self.input,"completion_tokens":self.output,"total_tokens":total,"prompt_tokens_details":{"cached_tokens":self.cached},
                    "completion_tokens_details":{"reasoning_tokens":self.reasoning}})
            }
            R => {
                json!({"input_tokens":self.input,"output_tokens":self.output,"total_tokens":total,"input_tokens_details":{"cached_tokens":self.cached},
                    "output_tokens_details":{"reasoning_tokens":self.reasoning}})
            }
            G => {
                json!({"promptTokenCount":self.input,"candidatesTokenCount":self.output,"totalTokenCount":total,"thoughtsTokenCount":self.reasoning,"cachedContentTokenCount":self.cached})
            }
        }
    }
}
#[derive(Default)]
struct Output {
    text: String,
    thinking: String,
    signature: String,
    calls: BTreeMap<usize, Call>,
    reason: String,
    usage: Usage,
    images: Vec<(String, String)>,
}
impl Output {
    fn finish(&self, p: Protocol) -> &'static str {
        let r = self.reason.to_ascii_lowercase();
        let tools = !self.calls.is_empty()
            || matches!(r.as_str(), "tool_calls" | "tool_use" | "function_call");
        let length = !tools && matches!(r.as_str(), "length" | "max_tokens" | "incomplete");
        let blocked = matches!(
            r.as_str(),
            "safety" | "recitation" | "content_filter" | "refusal"
        );
        match p {
            A if tools => "tool_use",
            A if length => "max_tokens",
            A => "end_turn",
            C if tools => "tool_calls",
            C if length => "length",
            C if blocked => "content_filter",
            C => "stop",
            R if length => "incomplete",
            R => "completed",
            G if length => "MAX_TOKENS",
            G if blocked => "SAFETY",
            G => "STOP",
        }
    }
    fn read(p: Protocol, b: &Value) -> Self {
        let mut o = Self::default();
        o.usage.merge(first(b, &["usage", "usageMetadata"]));
        let choice = &b["choices"][0];
        let candidate = &b["candidates"][0];
        let mut parts = vec![];
        match p {
            A => {
                parts = parse_parts(&b["content"]);
                o.reason = s(b, "stop_reason").into()
            }
            C => {
                let m = &choice["message"];
                parts = parse_parts(&m["content"]);
                o.thinking = string(first(m, &["reasoning_content", "reasoning"]));
                for t in arr(&m["tool_calls"]) {
                    parts.push(Part::Tool(Call::read(t, "")))
                }
                o.reason = s(choice, "finish_reason").into()
            }
            R => {
                for item in arr(&b["output"]) {
                    if item["type"] == "message" {
                        parts.extend(parse_parts(&item["content"]))
                    } else {
                        parts.extend(parse_parts(&json!([item])))
                    }
                }
                o.reason = s(b, "status").into()
            }
            G => {
                parts = parse_parts(&candidate["content"]["parts"]);
                o.reason = s(candidate, "finishReason").into()
            }
        }
        for part in parts {
            match part {
                Part::Text(t) => o.text.push_str(&t),
                Part::Think(t, sig) => {
                    o.thinking.push_str(&t);
                    o.signature = sig
                }
                Part::Tool(t) => {
                    o.calls.insert(o.calls.len(), t);
                }
                Part::Image(u, m) => o.images.push((u, m)),
                _ => (),
            }
        }
        o
    }
    fn remember_signatures(&self, h: &History) {
        for t in self.calls.values() {
            if !t.signature.is_empty() {
                h.put(format!("sig:{}", t.id), t.signature.clone().into())
            }
        }
    }
    fn encode(&self, p: Protocol, model: &str, key: &str) -> Value {
        let usage = self.usage.encode(p);
        let now = seconds();
        let finish = self.finish(p);
        let mut content = vec![];
        let mut tools: Vec<_> = self.calls.values().map(|t| t.encode(p)).collect();
        let text = &self.text;
        let thought = &self.thinking;
        if p == C {
            let mut msg = json!({"role":"assistant","content":text});
            if !tools.is_empty() {
                msg["tool_calls"] = tools.into();
                if text.is_empty() {
                    msg["content"] = Value::Null
                }
            }
            if !thought.is_empty() {
                msg["reasoning_content"] = thought.clone().into()
            }
            if !self.images.is_empty() {
                content.push(json!({"type":"text","text":text}));
                content.extend(self.images.iter().map(|(u, m)| image(p, u, m)));
                msg["content"] = content.into()
            }
            return json!({"id":key,"object":"chat.completion","created":now,"model":model,"choices":[{"index":0,"message":msg,"finish_reason":finish}],"usage":usage});
        }
        if !thought.is_empty() {
            content.push(match p {
                A => json!({"type":"thinking","thinking":thought,"signature":self.signature}),
                R => json!({"type":"reasoning","id":id("rs"),"status":"completed",
                    "summary":[{"type":"summary_text","text":thought}]}),
                _ => thought_part(thought, &self.signature),
            });
        }
        if !text.is_empty() || (content.is_empty() && tools.is_empty() && self.images.is_empty()) {
            content.push(match p {
                A => json!({"type":"text","text":text}),
                R => {
                    json!({"type":"message","id":id("msg"),"status":"completed","role":"assistant",
                    "content":[{"type":"output_text","text":text,"annotations":[]}]})
                }
                _ => json!({"text":text}),
            });
        }
        content.extend(self.images.iter().map(|(u, m)| image(p, u, m)));
        if p == R {
            for t in &mut tools {
                t["id"] = id("fc").into();
                t["status"] = "completed".into()
            }
        }
        content.extend(tools);
        match p {
            A => {
                json!({"id":key,"type":"message","role":"assistant","model":model,"content":content,"stop_reason":finish,"stop_sequence":null,"usage":usage})
            }
            R => {
                json!({"id":key,"object":"response","created_at":now,"completed_at":now,"status":finish,"model":model,"output":content,"usage":usage})
            }
            _ => {
                json!({"modelVersion":model,"candidates":[{"index":0,"content":{"role":"model","parts":content},"finishReason":finish}],"usageMetadata":usage})
            }
        }
    }
}
fn response_id(to: Protocol) -> String {
    match to {
        A => id("msg"),
        C => format!("chatcmpl-{}", uid()),
        R => id("resp"),
        G => id("gem"),
    }
}
pub fn translate_response(from: Protocol, to: Protocol, b: &Value, model: &str) -> Value {
    response_with_history(from, to, b, model, &History::default())
}
pub(crate) fn response_with_history(
    from: Protocol,
    to: Protocol,
    b: &Value,
    model: &str,
    h: &History,
) -> Value {
    if from == to {
        return b.clone();
    }
    if let Some(e) = b.get("error").filter(|e| !e.is_null()) {
        return to.error(502, "upstream_error", s(e, "message"));
    }
    let o = Output::read(from, b);
    o.remember_signatures(h);
    o.encode(to, model, &response_id(to))
}

/// Framing is byte based: an HTTP chunk may end in the middle of a UTF-8 character or CRLF.
#[derive(Default)]
pub struct SseParser {
    bom_checked: bool,
    skip_lf: bool,
    pending: Vec<u8>,
    event: String,
    data: Option<String>,
}
impl SseParser {
    // Both passthrough redaction and translation consume LF/CRLF lines. A CR
    // dispatches immediately, even if its optional LF arrives in a later read.
    fn append(&mut self, mut bytes: &[u8]) -> usize {
        let old = self.pending.len();
        if bytes.is_empty() {
            return old;
        }
        if self.skip_lf {
            bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
        }
        self.skip_lf = bytes.ends_with(b"\r");
        while let Some(i) = bytes.iter().position(|&b| b == b'\r') {
            self.pending.extend_from_slice(&bytes[..=i]);
            self.pending.push(b'\n');
            bytes = &bytes[i + 1..];
            bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
        }
        self.pending.extend_from_slice(bytes);
        if !self.bom_checked {
            const BOM: &[u8] = b"\xef\xbb\xbf";
            if self.pending.starts_with(BOM) {
                self.pending.drain(..BOM.len());
                self.bom_checked = true;
                return 0;
            }
            self.bom_checked = !BOM.starts_with(&self.pending);
        }
        old
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<(String, String)>, ChannelError> {
        self.append(bytes);
        let mut frames = vec![];
        let mut start = 0;
        while let Some(n) = self.pending[start..].iter().position(|c| *c == b'\n') {
            let line = std::str::from_utf8(&self.pending[start..start + n])
                .map_err(bad)?
                .trim_end_matches('\r');
            start += n + 1;
            if line.is_empty() {
                if let Some(data) = self.data.take() {
                    frames.push((std::mem::take(&mut self.event), data));
                }
                self.event.clear()
            } else if let Some((field, value)) = line.split_once(':') {
                let value = value.strip_prefix(' ').unwrap_or(value);
                match field {
                    "data" => match &mut self.data {
                        Some(data) => {
                            data.push('\n');
                            data.push_str(value);
                        }
                        None => self.data = Some(value.into()),
                    },
                    "event" => self.event = value.into(),
                    _ => (),
                }
            }
        }
        self.pending.drain(..start);
        Ok(frames)
    }
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Block {
    Thinking,
    Text,
    Tool(usize),
}
use Block::{Text, Thinking, Tool};
fn data(v: Value) -> String {
    format!("data: {v}\n\n")
}
fn event(kind: &str, mut body: Value) -> String {
    body["type"] = kind.into();
    format!("event: {kind}\ndata: {body}\n\n")
}
/// Incremental SSE transducer. Tool argument fragments stay keyed by upstream index.
pub struct StreamTranslator {
    from: Protocol,
    to: Protocol,
    model: String,
    key: String,
    created: u64,
    parser: SseParser,
    output: Output,
    indices: BTreeMap<Block, usize>,
    items: Vec<Value>,
    anthropic_block: Option<Block>,
    anthropic_index: usize,
    seq: usize,
    started: bool,
    done: bool,
    history: History,
    pub(crate) error: Option<String>,
    pub(crate) completed: Option<Value>,
}
impl StreamTranslator {
    pub fn new(from: Protocol, to: Protocol, model: &str) -> Self {
        Self {
            from,
            to,
            model: model.into(),
            key: response_id(to),
            created: seconds(),
            parser: SseParser::default(),
            output: Output::default(),
            indices: BTreeMap::new(),
            items: vec![],
            anthropic_block: None,
            anthropic_index: 0,
            seq: 0,
            started: false,
            done: false,
            history: History::default(),
            error: None,
            completed: None,
        }
    }
    pub(crate) fn with_history(mut self, h: History) -> Self {
        self.history = h;
        self
    }
    pub fn is_done(&self) -> bool {
        self.done
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<String, ChannelError> {
        if self.from == self.to {
            // A data field can be just one line of a multi-line JSON event.
            let old = self.parser.append(bytes);
            let pending = &mut self.parser.pending;
            let Some(end) = (old..pending.len()).rev().find_map(|i| {
                (pending[i] == b'\n'
                    && (pending[..i].ends_with(b"\n") || pending[..i].ends_with(b"\n\r")))
                .then_some(i + 1)
            }) else {
                return Ok(String::new());
            };
            if !self.started {
                let lines = std::str::from_utf8(&pending[..end]).map_err(bad)?;
                let Some(data) = lines.lines().find_map(|line| {
                    line.strip_prefix("data:")
                        .map(str::trim)
                        .filter(|v| !v.is_empty())
                }) else {
                    return Ok(String::new());
                };
                if data == "[DONE]" {
                    pending.clear();
                    self.done = true;
                    return Ok(String::new());
                }
                self.started = true;
            }
            return String::from_utf8(pending.drain(..end).collect()).map_err(bad);
        }
        let mut out = Vec::new();
        for (kind, payload) in self.parser.push(bytes)? {
            if self.done {
                break;
            }
            if payload.trim() == "[DONE]" {
                if self.started {
                    out.extend_from_slice(self.terminal().as_bytes());
                } else {
                    self.done = true;
                }
                break;
            }
            let mut v: Value =
                serde_json::from_str(&payload).map_err(|e| err("invalid_upstream_json", e))?;
            if !kind.is_empty() && v.is_object() && v["type"].is_null() {
                v["type"] = kind.into()
            }
            self.decode(&v, &mut out)
        }
        String::from_utf8(out).map_err(bad)
    }
    pub fn finish(&mut self) -> Result<String, ChannelError> {
        if self.from == self.to {
            self.done = true;
            let tail = String::from_utf8(std::mem::take(&mut self.parser.pending)).map_err(bad)?;
            if !self.started
                && !tail
                    .lines()
                    .filter_map(|line| line.strip_prefix("data:"))
                    .any(|v| !matches!(v.trim(), "" | "[DONE]"))
            {
                return Ok(String::new());
            }
            return Ok(tail);
        }
        let mut out = self.push(b"\n\n")?;
        if self.started && !self.done {
            out += &self.terminal()
        }
        self.done = true;
        Ok(out)
    }
    fn response_event(&mut self, kind: &str, mut v: Value) -> String {
        v["sequence_number"] = self.seq.into();
        self.seq += 1;
        event(kind, v)
    }
    fn chat(&self, delta: Value, finish: Option<&str>) -> String {
        let mut v = json!({
            "id":self.key, "created":self.created, "object":"chat.completion.chunk", "model":self.model,
            "choices":[{"index":0,"delta":delta,"finish_reason":finish}]
        });
        if finish.is_none() {
            return data(v);
        }
        let end = format!("data: {v}\n\n");
        v["choices"] = json!([]);
        v["usage"] = self.output.usage.encode(C);
        end + &data(v)
    }
    fn gem(&self, part: Value) -> String {
        data(
            json!({"modelVersion":self.model,"candidates":[{"index":0,"content":{"role":"model","parts":[part]}}]}),
        )
    }
    fn start(&mut self) -> String {
        if self.started {
            return String::new();
        }
        self.started = true;
        match self.to {
            A => {
                let mut usage = self.output.usage.encode(A);
                usage["output_tokens"] = 0.into();
                event(
                    "message_start",
                    json!({"message":{
                        "id":self.key, "type":"message", "role":"assistant", "model":self.model,
                        "content":[], "usage":usage, "stop_reason":null, "stop_sequence":null
                    }}),
                )
            }
            C => self.chat(json!({"role":"assistant"}), None),
            R => {
                let v = json!({"response":{"id":self.key,"object":"response","status":"in_progress","model":self.model,"output":[],"usage":null,"created_at":self.created}});
                self.response_event("response.created", v.clone())
                    + &self.response_event("response.in_progress", v)
            }
            G => String::new(),
        }
    }
    fn open(&mut self, block: Block) -> String {
        if self.indices.contains_key(&block) {
            return String::new();
        }
        let mut out = String::new();
        let i = if self.to == R {
            // Codex consumes each text/reasoning item to completion before the next item starts.
            for previous in [Text, Thinking] {
                if let Some(index) = self.indices.remove(&previous) {
                    out += &self.close_item(previous, index);
                    if previous == Text {
                        self.output.text.clear();
                    } else {
                        self.output.thinking.clear();
                    }
                }
            }
            self.items.len()
        } else {
            self.indices.len()
        };
        self.indices.insert(block, i);
        match self.to {
            A => unreachable!("Anthropic has sequential blocks"),
            R => {
                let item = match block {
                    Text => {
                        json!({"id":id("msg"),"type":"message","role":"assistant","status":"in_progress","content":[]})
                    }
                    Thinking => {
                        json!({"id":id("rs"),"type":"reasoning","status":"in_progress","summary":[]})
                    }
                    Tool(n) => {
                        let t = &self.output.calls[&n];
                        json!({"id":id("fc"),"type":"function_call","call_id":t.id,"name":t.name,"arguments":"","status":"in_progress"})
                    }
                };
                out += &self.response_event(
                    "response.output_item.added",
                    json!({"output_index":i,"item":item}),
                );
                if block == Text {
                    out += &self.response_event(
                        "response.content_part.added",
                        json!({
                            "item_id":item["id"],"output_index":i,"content_index":0,
                            "part":{"type":"output_text","text":"","annotations":[]}
                        }),
                    )
                }
                if block == Thinking {
                    out += &self.response_event(
                        "response.reasoning_summary_part.added",
                        json!({
                            "item_id":item["id"],"output_index":i,"summary_index":0,
                            "part":{"type":"summary_text","text":""}
                        }),
                    )
                }
                self.items.push(item);
                out
            }
            C => {
                if let Tool(n) = block {
                    let t = &self.output.calls[&n];
                    self.chat(json!({"tool_calls":[{"index":self.tool_index(n),"id":t.id,"type":"function","function":{"name":t.name,"arguments":""}}]}),None)
                } else {
                    String::new()
                }
            }
            G => String::new(),
        }
    }
    fn tool_index(&self, n: usize) -> usize {
        self.indices
            .iter()
            .filter(|(b, i)| matches!(b, Tool(_)) && **i < self.indices[&Tool(n)])
            .count()
    }
    fn close_anthropic(&mut self) -> String {
        let Some(block) = self.anthropic_block.take() else {
            return String::new();
        };
        let i = self.anthropic_index;
        self.anthropic_index += 1;
        let mut out = String::new();
        if block == Thinking && !self.output.signature.is_empty() {
            out += &event(
                "content_block_delta",
                json!({"index":i,"delta":{
                "type":"signature_delta","signature":std::mem::take(&mut self.output.signature)}}),
            );
        }
        if let Tool(n) = block
            && self.output.calls[&n].arguments.is_empty()
        {
            out += &event(
                "content_block_delta",
                json!({"index":i,"delta":{
                "type":"input_json_delta","partial_json":"{}"}}),
            );
        }
        out + &event("content_block_stop", json!({"index":i}))
    }
    fn open_anthropic(&mut self, block: Block) -> String {
        let mut out = String::new();
        if self.anthropic_block != Some(block) {
            out += &self.close_anthropic();
            self.anthropic_block = Some(block);
            let content = match block {
                Text => json!({"type":"text","text":""}),
                Thinking => json!({"type":"thinking","thinking":"","signature":""}),
                Tool(n) => {
                    let call = &self.output.calls[&n];
                    json!({"type":"tool_use","id":call.id,"name":call.name,"input":{}})
                }
            };
            out += &event(
                "content_block_start",
                json!({"index":self.anthropic_index,"content_block":content}),
            );
        }
        out
    }
    fn anthropic_delta(&mut self, block: Block, t: &str) -> String {
        let mut out = self.open_anthropic(block);
        if !t.is_empty() {
            let delta = match block {
                Text => unreachable!("text_delta writes directly"),
                Thinking => json!({"type":"thinking_delta","thinking":t}),
                Tool(_) => json!({"type":"input_json_delta","partial_json":t}),
            };
            out += &event(
                "content_block_delta",
                json!({"index":self.anthropic_index,"delta":delta}),
            );
        }
        out
    }
    fn delta(&mut self, block: Block, t: &str) -> String {
        if t.is_empty() && !matches!(block, Tool(_)) {
            return String::new();
        }
        match block {
            Text => unreachable!("text_delta writes directly"),
            Thinking => self.output.thinking.push_str(t),
            Tool(n) => self
                .output
                .calls
                .entry(n)
                .or_default()
                .arguments
                .push_str(t),
        }
        if self.to == A {
            // Chat may interleave parallel tool arguments. Only one Anthropic block may be open.
            if let Tool(n) = block {
                let i = self.indices.len();
                self.indices.entry(block).or_insert(i);
                if self.anthropic_block != Some(Tool(n)) && self.indices.len() > 1 {
                    return String::new();
                }
            }
            return self.anthropic_delta(block, t);
        }
        let mut out = self.open(block);
        if t.is_empty() {
            return out;
        }
        let i = self.indices[&block];
        let frame = match (self.to, block) {
            (C, Thinking) => self.chat(json!({"reasoning_content":t}), None),
            (C, Tool(n)) => self.chat(
                json!({"tool_calls":[{"index":self.tool_index(n),"function":{"arguments":t}}]}),
                None,
            ),
            (R, Thinking) => self.response_event(
                "response.reasoning_summary_text.delta",
                json!({"item_id":self.items[i]["id"],"output_index":i,"delta":t,"summary_index":0}),
            ),
            (R, Tool(n)) => self.response_event(
                "response.function_call_arguments.delta",
                json!({"item_id":self.items[i]["id"],"output_index":i,"delta":t,"call_id":self.output.calls[&n].id}),
            ),
            (G, Thinking) => self.gem(thought_part(t, &self.output.signature)),
            (G, Tool(_)) => String::new(),
            (A, _) | (_, Text) => unreachable!("handled separately"),
        };
        out += &frame;
        out
    }
    fn call(&mut self, n: usize, mut t: Call) -> String {
        let args = std::mem::take(&mut t.arguments);
        self.output.calls.entry(n).or_insert(t);
        self.delta(Tool(n), &args)
    }
    fn close_item(&mut self, b: Block, i: usize) -> String {
        let mut item = self.items[i].clone();
        let mut out = String::new();
        let mut v = json!({"item_id":item["id"],"output_index":i});
        match b {
            Text => {
                v["content_index"] = 0.into();
                v["text"] = self.output.text.clone().into();
                out += &self.response_event("response.output_text.done", v);
                let part = json!({"type":"output_text","text":self.output.text,"annotations":[]});
                out += &self.response_event(
                    "response.content_part.done",
                    json!({"item_id":item["id"],"output_index":i,"content_index":0,"part":part}),
                );
                item["content"] = json!([part])
            }
            Thinking => {
                v["summary_index"] = 0.into();
                v["text"] = self.output.thinking.clone().into();
                out += &self.response_event("response.reasoning_summary_text.done", v);
                let part = json!({"type":"summary_text","text":self.output.thinking});
                out += &self.response_event(
                    "response.reasoning_summary_part.done",
                    json!({"item_id":item["id"],"output_index":i,"summary_index":0,"part":part}),
                );
                item["summary"] = json!([part])
            }
            Tool(n) => {
                item["arguments"] = self.output.calls[&n].encode(R)["arguments"].clone();
                v["arguments"] = item["arguments"].clone();
                v["call_id"] = item["call_id"].clone();
                v["name"] = item["name"].clone();
                out += &self.response_event("response.function_call_arguments.done", v)
            }
        }
        item["status"] = "completed".into();
        out += &self.response_event(
            "response.output_item.done",
            json!({"output_index":i,"item":item}),
        );
        self.items[i] = item;
        out
    }
    fn terminal(&mut self) -> String {
        if self.done {
            return String::new();
        }
        self.done = true;
        let mut out = self.start();
        self.output.remember_signatures(&self.history);
        let finish = self.output.finish(self.to);
        let usage = self.output.usage.encode(self.to);
        let mut blocks: Vec<_> = self.indices.iter().map(|(&k, &i)| (k, i)).collect();
        blocks.sort_by_key(|(_, i)| *i);
        match self.to {
            A => {
                out += &self.close_anthropic();
                for (block, _) in blocks.into_iter().skip(1) {
                    if let Tool(n) = block {
                        let arguments = self.output.calls[&n].arguments.clone();
                        out += &self.anthropic_delta(block, &arguments);
                        out += &self.close_anthropic();
                    }
                }
                out += &event(
                    "message_delta",
                    json!({"delta":{"stop_reason":finish,"stop_sequence":null},"usage":usage}),
                );
                out += &event("message_stop", json!({}))
            }
            C => {
                out += &self.chat(json!({}), Some(finish));
                out += "data: [DONE]\n\n"
            }
            R => {
                for (b, i) in blocks {
                    out += &self.close_item(b, i)
                }
                let reply = json!({"id":self.key,"model":self.model,"object":"response","status":finish,"created_at":self.created,"completed_at":seconds(),"output":self.items,"usage":usage});

                out +=
                    &self.response_event(&format!("response.{finish}"), json!({"response":reply}));
                self.completed = Some(reply)
            }
            G => {
                for t in self.output.calls.values() {
                    out += &self.gem(t.encode(G))
                }
                out += &data(
                    json!({"modelVersion":self.model,"candidates":[{"index":0,"finishReason":finish,"content":{"role":"model","parts":[]}}],"usageMetadata":usage}),
                )
            }
        }
        out
    }
    pub(crate) fn fail(&mut self, code: &str, msg: &str) -> String {
        self.error = Some(format!("{code}: {msg}"));
        self.done = true;
        let v = self.to.error(502, code, msg);
        match self.to {
            A => event("error", v),
            R => self.response_event(
                "response.failed",
                json!({"response":{
                "id":self.key,"object":"response","status":"failed","model":self.model,
                "output":[],"error":v["error"]}}),
            ),
            C => data(v) + "data: [DONE]\n\n",
            G => data(v),
        }
    }
    fn text_delta(&mut self, out: &mut Vec<u8>, text: &str) {
        // Keep framing static, but let serde escape every dynamic field directly
        // into the shared chunk (including model names and response IDs).
        fn field(out: &mut Vec<u8>, prefix: &[u8], value: impl serde::Serialize) {
            out.extend_from_slice(prefix);
            serde_json::to_writer(out, &value).expect("JSON delta field");
        }
        if text.is_empty() {
            return;
        }
        self.output.text.push_str(text);
        let start = if self.to == A {
            self.open_anthropic(Text)
        } else {
            self.open(Text)
        };
        out.extend_from_slice(start.as_bytes());
        out.reserve(text.len() + 192);
        match self.to {
            A => {
                out.extend_from_slice(b"event: content_block_delta\n");
                field(out, br#"data: {"index":"#, self.anthropic_index);
                field(out, br#","delta":{"type":"text_delta","text":"#, text);
                out.extend_from_slice(br#"},"type":"content_block_delta"}"#);
            }
            C => {
                field(out, br#"data: {"id":"#, &self.key);
                field(out, br#","created":"#, self.created);
                field(
                    out,
                    br#","object":"chat.completion.chunk","model":"#,
                    &self.model,
                );
                field(out, br#","choices":[{"index":0,"delta":{"content":"#, text);
                out.extend_from_slice(br#"},"finish_reason":null}]}"#);
            }
            R => {
                let i = self.indices[&Text];
                out.extend_from_slice(b"event: response.output_text.delta\n");
                field(out, br#"data: {"item_id":"#, &self.items[i]["id"]);
                field(out, br#","output_index":"#, i);
                field(out, br#","delta":"#, text);
                field(out, br#","content_index":0,"sequence_number":"#, self.seq);
                self.seq += 1;
                out.extend_from_slice(br#","type":"response.output_text.delta"}"#);
            }
            G => {
                field(out, br#"data: {"modelVersion":"#, &self.model);
                field(
                    out,
                    br#","candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"#,
                    text,
                );
                out.extend_from_slice(b"}]}}]}");
            }
        }
        out.extend_from_slice(b"\n\n");
    }
    fn decode(&mut self, v: &Value, out: &mut Vec<u8>) {
        let kind = s(v, "type");
        if kind == "ping" {
            return;
        }
        if kind == "error" || kind == "response.failed" || !v["error"].is_null() {
            let e = if kind == "response.failed" {
                &v["response"]["error"]
            } else {
                v.get("error").unwrap_or(v)
            };
            let error = self.fail(
                first(e, &["type", "code", "status"])
                    .as_str()
                    .unwrap_or("upstream_error"),
                e["message"].as_str().unwrap_or("upstream stream error"),
            );
            out.extend_from_slice(error.as_bytes());
            return;
        }
        self.output
            .usage
            .merge(first(v, &["usage", "usageMetadata"]));
        self.output.usage.merge(&v["message"]["usage"]);
        self.output.usage.merge(&v["response"]["usage"]);
        out.extend_from_slice(self.start().as_bytes());
        let n = first(v, &["index", "output_index"])
            .as_u64()
            .unwrap_or_default() as usize;
        let d = &v["delta"];
        match self.from {
            C => {
                let c = &v["choices"][0];
                let d = &c["delta"];
                out.extend_from_slice(
                    self.delta(
                        Thinking,
                        &string(first(d, &["reasoning_content", "reasoning"])),
                    )
                    .as_bytes(),
                );
                self.text_delta(out, s(d, "content"));
                for (i, t) in arr(&d["tool_calls"]).iter().enumerate() {
                    let n = t["index"].as_u64().map_or(i, |x| x as usize);
                    out.extend_from_slice(self.call(n, Call::read(t, "")).as_bytes())
                }
                if let Some(reason) = c["finish_reason"].as_str() {
                    self.output.reason = reason.into()
                }
            }
            A => match kind {
                "content_block_start" => {
                    let b = &v["content_block"];
                    match s(b, "type") {
                        "tool_use" => {
                            let mut t = Call::read(b, "");
                            if t.arguments == "{}" {
                                t.arguments.clear()
                            }
                            out.extend_from_slice(self.call(n, t).as_bytes())
                        }
                        "thinking" => {
                            self.output.signature = s(b, "signature").into();
                            out.extend_from_slice(self.delta(Thinking, s(b, "thinking")).as_bytes())
                        }
                        _ => self.text_delta(out, s(b, "text")),
                    }
                }
                "content_block_delta" => match s(d, "type") {
                    "thinking_delta" => {
                        out.extend_from_slice(self.delta(Thinking, s(d, "thinking")).as_bytes())
                    }
                    "signature_delta" => self.output.signature.push_str(s(d, "signature")),
                    "input_json_delta" if self.output.calls.contains_key(&n) => {
                        out.extend_from_slice(self.delta(Tool(n), s(d, "partial_json")).as_bytes())
                    }
                    _ => self.text_delta(out, s(d, "text")),
                },
                "message_delta" => self.output.reason = s(d, "stop_reason").into(),
                "message_stop" => out.extend_from_slice(self.terminal().as_bytes()),
                _ => (),
            },
            R => match kind {
                "response.output_text.delta" | "response.refusal.delta" => {
                    self.text_delta(out, s(v, "delta"))
                }
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    out.extend_from_slice(self.delta(Thinking, s(v, "delta")).as_bytes())
                }
                "response.output_item.added" if v["item"]["type"] == "function_call" => {
                    out.extend_from_slice(self.call(n, Call::read(&v["item"], "")).as_bytes())
                }
                "response.function_call_arguments.delta"
                | "response.function_call_arguments.done"
                    if self.output.calls.contains_key(&n) =>
                {
                    if kind.ends_with("delta") {
                        out.extend_from_slice(self.delta(Tool(n), s(v, "delta")).as_bytes())
                    } else if self.output.calls[&n].arguments.is_empty() {
                        out.extend_from_slice(self.delta(Tool(n), s(v, "arguments")).as_bytes())
                    }
                }
                "response.output_item.done"
                    if v["item"]["type"] == "function_call"
                        && !self.output.calls.contains_key(&n) =>
                {
                    out.extend_from_slice(self.call(n, Call::read(&v["item"], "")).as_bytes())
                }
                "response.completed" | "response.incomplete" => {
                    let full = Output::read(R, &v["response"]);
                    if self.output.thinking.is_empty() {
                        out.extend_from_slice(self.delta(Thinking, &full.thinking).as_bytes())
                    }
                    if self.output.text.is_empty() {
                        self.text_delta(out, &full.text)
                    }
                    if self.output.calls.is_empty() {
                        for (i, t) in full.calls {
                            out.extend_from_slice(self.call(i, t).as_bytes())
                        }
                    }
                    self.output.reason = if kind == "response.incomplete" {
                        "incomplete".into()
                    } else {
                        full.reason
                    };
                    out.extend_from_slice(self.terminal().as_bytes())
                }
                _ => (),
            },
            G => {
                let o = Output::read(G, v);
                if !o.signature.is_empty() {
                    self.output.signature = o.signature
                }
                out.extend_from_slice(self.delta(Thinking, &o.thinking).as_bytes());
                self.text_delta(out, &o.text);
                for t in o.calls.into_values() {
                    out.extend_from_slice(self.call(self.output.calls.len(), t).as_bytes())
                }
                if !o.reason.is_empty() {
                    self.output.reason = o.reason;
                    out.extend_from_slice(self.terminal().as_bytes())
                }
            }
        }
    }
}

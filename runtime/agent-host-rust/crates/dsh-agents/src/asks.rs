use crate::{ChannelError, bad, s};
use serde_json::{Value, json};

pub(crate) struct Prompt {
    pub kind: &'static str,
    request: Value,
    answers: Vec<Value>,
}
fn clip(text: &str, len: usize) -> String {
    if text.chars().count() <= len {
        return text.into();
    }
    text.chars().take(len - 1).chain(['…']).collect()
}
impl Prompt {
    pub fn new(kind: &'static str, request: Value) -> Self {
        Self {
            kind,
            request,
            answers: vec![],
        }
    }
    pub fn shown(&self) -> Option<Value> {
        let r = &self.request;
        let id = s(r, "requestId");
        if self.kind == "permission" {
            let title = ["title", "displayName", "toolName", "name"]
                .iter()
                .map(|k| s(r, k))
                .find(|v| !v.is_empty())
                .unwrap_or("Permission");
            let mut view = json!({"id":id,"kind":"permission","title":clip(title,200),"options":r["options"],"free":false});
            if let Some(text) = [
                &r["command"],
                &r["input"]["command"],
                &r["input"]["file_path"],
                &r["blockedPath"],
                &r["description"],
                &r["reason"],
            ]
            .into_iter()
            .filter_map(Value::as_str)
            .find(|t| !t.is_empty())
            {
                view["text"] = clip(text, 4000).into()
            }
            return Some(view);
        }
        let questions = r["questions"].as_array()?;
        if questions.iter().any(|q| {
            q["secret"] == true
                || q["purpose"] == "auth"
                || q["link"].is_object()
                || !s(q, "link").is_empty()
        }) {
            return None;
        }
        let part = self.answers.len();
        let q = questions.get(part)?;
        let id = if questions.len() > 1 {
            format!("{id}#{part}")
        } else {
            id.to_owned()
        };
        let choices = q["options"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, v)| json!({"id":i.to_string(),"label":s(v,"label"),"kind":"choice"}))
            .collect::<Vec<_>>();
        let title = if let Some(header) = q["header"].as_str() {
            clip(header, 200)
        } else {
            clip(
                &s(q, "question")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
                60,
            )
        };
        let text = [s(q, "question"), s(q, "detail")]
            .into_iter()
            .filter(|v| !v.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let mut view = json!({"id":id,"title":title,"kind":"question","options":choices,"free":choices.is_empty()||q["hideCustomInput"]!=true});
        if !text.is_empty() {
            view["text"] = clip(&text, 4000).into()
        }
        Some(view)
    }
    pub fn take(&mut self, view: &Value, m: &Value) -> Result<Option<Value>, ChannelError> {
        let choice = view["options"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|v| v["id"] == m["option"]);
        let text = s(m, "text");
        if self.kind == "permission" {
            let picked = choice.ok_or_else(|| bad("option is not one this permission offers"))?;
            let mut response = json!({"kind":picked["kind"]});
            match s(picked, "kind") {
                "allow-always" => response["optionId"] = picked["id"].clone(),
                "reject" if !text.trim().is_empty() => response["message"] = text.into(),
                _ => {}
            }
            return Ok(Some(response));
        }
        if choice.is_none() && m["option"].is_string() {
            return Err(bad("option is not one this question offers"));
        }
        if choice.is_none() && text.trim().is_empty() {
            return Err(bad("an option or text is required"));
        }
        let parts = self.request["questions"]
            .as_array()
            .ok_or_else(|| bad("missing questions"))?;
        let part = parts
            .get(self.answers.len())
            .ok_or_else(|| bad("question already answered"))?;
        let mut answer =
            json!({"selected":choice.into_iter().map(|v|&v["label"]).collect::<Vec<_>>()});
        if let Some(id) = part.get("id") {
            answer["id"] = id.clone()
        }
        if !text.trim().is_empty() {
            if view["free"] == false {
                return Err(bad("this question takes no words of your own"));
            }
            answer["custom"] = text.into();
        }
        self.answers.push(answer);
        Ok((self.answers.len() == parts.len()).then(|| json!({"answers":self.answers})))
    }
}

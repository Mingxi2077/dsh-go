use serde_json::Value;

pub(super) struct Redactions(Vec<String>);
impl Redactions {
    pub(super) fn new<'a>(keys: impl IntoIterator<Item = &'a str>) -> Self {
        let mut patterns = Vec::new();
        for key in keys.into_iter().filter(|k| !k.is_empty()) {
            let quoted = serde_json::to_string(key).expect("JSON string");
            for pattern in [key, &quoted[1..quoted.len() - 1]] {
                if !patterns.iter().any(|p| p == pattern) {
                    patterns.push(pattern.to_owned());
                }
            }
        }
        // A raw key ending in a backslash can be a prefix of its JSON spelling.
        // Replacing it first would leave a stray escape before the closing quote.
        patterns.sort_by_key(|p| std::cmp::Reverse(p.len()));
        Self(patterns)
    }
    fn candidate(&self, text: &str) -> bool {
        text.contains(r"\u") || text.contains(r"\/") || self.0.iter().any(|p| text.contains(p))
    }
    pub(super) fn text(&self, mut text: String) -> String {
        for pattern in &self.0 {
            if text.contains(pattern) {
                text = text.replace(pattern, "[REDACTED]");
            }
        }
        text
    }
    pub(super) fn scrub(&self, v: &mut Value) {
        match v {
            Value::String(s) => *s = self.text(std::mem::take(s)),
            Value::Array(items) => items.iter_mut().for_each(|item| self.scrub(item)),
            Value::Object(fields) => {
                for (name, mut value) in std::mem::take(fields) {
                    self.scrub(&mut value);
                    fields.insert(self.text(name), value);
                }
            }
            _ => (),
        }
    }
    pub(super) fn clean(&self, text: String) -> String {
        if !self.candidate(&text) {
            return text;
        }
        match serde_json::from_str(&text) {
            Ok(mut v) => {
                self.scrub(&mut v);
                v.to_string()
            }
            Err(_) => self.text(text),
        }
    }
    pub(super) fn sse(&self, events: String) -> String {
        if !self.candidate(&events) {
            return events;
        }
        let mut out = String::with_capacity(events.len());
        let mut start = 0;
        let mut end = 0;
        for line in events.split_inclusive('\n') {
            if matches!(line, "\n" | "\r\n") {
                self.event(&events[start..end], &mut out);
                out.push_str(line);
                start = end + line.len();
            }
            end += line.len();
        }
        self.event(&events[start..], &mut out);
        out
    }
    fn event(&self, event: &str, out: &mut String) {
        if !self.candidate(event) {
            out.push_str(event);
            return;
        }
        // SSE joins all data fields with LF before interpreting a JSON value.
        let mut fields = event.lines().filter_map(|line| line.strip_prefix("data:"));
        let mut json = fields.next().and_then(|first| {
            let mut data = first.to_owned();
            for field in fields {
                data.push('\n');
                data.push_str(field);
            }
            let mut v = serde_json::from_str(&data).ok()?;
            self.scrub(&mut v);
            Some(v.to_string())
        });
        let is_json = json.is_some();
        for line in event.split_inclusive('\n') {
            let body = line.trim_end_matches(['\r', '\n']);
            if let Some((name, value)) = body.split_once(':') {
                if name == "data" && is_json {
                    let Some(data) = json.take() else { continue };
                    out.push_str("data: ");
                    out.push_str(&data);
                } else if name == "data" && value.trim() == "[DONE]" {
                    out.push_str(body);
                } else {
                    out.push_str(name);
                    out.push(':');
                    out.push_str(&self.text(value.into()));
                }
            } else {
                out.push_str(&self.text(body.into()));
            }
            out.push_str(&line[body.len()..]);
        }
    }
}

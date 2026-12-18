use super::*;
pub struct Mock {
    id: String,
}
impl Mock {
    pub fn new(id: Option<String>) -> Self {
        Self {
            id: id.unwrap_or_else(uid),
        }
    }
}
#[async_trait]
impl AgentDriver for Mock {
    fn id(&self) -> &str {
        &self.id
    }
    async fn turn(&mut self, input: Value, ctl: &mut Input, out: &Events) -> Reply {
        let text = s(&input, "text");
        if text == "!uncertain" {
            return Err(failed("mock transport lost after write"));
        }
        emit(out, json!({"type":"driver.accepted"}));
        if text == "!exit" {
            return Err(failed("mock exited"));
        }
        if text == "!permission" || text == "!question" {
            let id = uid();
            let kind = &text[1..];
            if kind == "permission" {
                permission(
                    out,
                    &json!(id),
                    &json!({"tool_name":"mock","title":"Continue?"}),
                );
            } else {
                emit(
                    out,
                    json!({"type":"question.request","request":{"requestId":id,"questions":[{"id":"a","question":"Continue?","options":[{"label":"Yes"}]},{"id":"b","question":"Ready?","options":[{"label":"Ready"}]}]}}),
                );
            }
            match ctl.recv().await {
                Some(Control::Answer(_, d)) if d["kind"] != "reject" => {}
                _ => return Ok("cancelled".into()),
            }
        }
        if text == "!hang" {
            ctl.recv().await;
            return Ok("cancelled".into());
        }
        for chunk in text.split_inclusive(['\n', '|']) {
            tokio::select! {_=ctl.recv()=>return Ok("cancelled".into()),_=tokio::time::sleep(Duration::from_millis(2))=>delta(out,"text",chunk)}
        }
        Ok("completed".into())
    }
}

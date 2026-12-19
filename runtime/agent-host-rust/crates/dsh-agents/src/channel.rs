use serde_json::{Map, Value};
use std::str::FromStr;

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ChannelError {
    pub code: String,
    pub message: String,
}

macro_rules! operations {
    ($($op:ident => $name:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum AgentOp { $($op),+ }

        impl AgentOp {
            pub const ALL: [Self; 70] = [$(Self::$op),+];

            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$op => $name),+ }
            }
        }

        impl FromStr for AgentOp {
            type Err = ChannelError;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($name => Ok(Self::$op),)+
                    _ => Err(ChannelError {
                        code: "unknown-op".into(),
                        message: format!("unknown op {s}"),
                    }),
                }
            }
        }
    };
}

// 68 commands.js operations plus link and detach from the WebSocket carrier.
operations! {
    PeerDefaults => "peer-defaults",
    RoomOpen => "room-open",
    RoomSay => "room-say",
    RoomFile => "room-file",
    RoomMade => "room-made",
    RoomAdd => "room-add",
    RoomAssign => "room-assign",
    RoomAnswer => "room-answer",
    RoomStop => "room-stop",
    RoomSeatRemove => "room-seat-remove",
    RoomSeatRename => "room-seat-rename",
    RoomSeatRebind => "room-seat-rebind",
    RoomDelete => "room-delete",
    BackendPathSet => "backend-path-set",
    RoomSeatMode => "room-seat-mode",
    AskAnswer => "ask-answer",
    CustomAgents => "custom-agents",
    CustomAgentAdd => "custom-agent-add",
    CustomAgentRemove => "custom-agent-remove",
    ApiKeys => "api-keys",
    ApiKeySave => "api-key-save",
    ApiKeyUse => "api-key-use",
    ApiKeyRemove => "api-key-remove",
    Channels => "channels",
    ChannelSave => "channel-save",
    ChannelUse => "channel-use",
    ChannelRemove => "channel-remove",
    ChannelModels => "channel-models",
    ChannelTest => "channel-test",
    GatewayStatus => "gateway-status",
    ChannelDsh => "channel-dsh",
    List => "list",
    Settings => "settings",
    Sessions => "sessions",
    Preview => "preview",
    Install => "install",
    Auth => "auth",
    Open => "open",
    Attach => "attach",
    Close => "close",
    CloseAll => "close-all",
    Capabilities => "capabilities",
    Handoff => "handoff",
    Submit => "submit",
    Cancel => "cancel",
    Submission => "submission",
    Permission => "permission",
    Question => "question",
    Model => "model",
    Mode => "mode",
    Effort => "effort",
    Compact => "compact",
    Init => "init",
    Context => "context",
    Goal => "goal",
    SubagentStop => "subagent-stop",
    SubagentHistory => "subagent-history",
    McpReconnect => "mcp-reconnect",
    McpToggle => "mcp-toggle",
    Rename => "rename",
    TaskStop => "task-stop",
    TaskOutput => "task-output",
    Account => "account",
    Commands => "commands",
    Inventory => "inventory",
    InstructionFile => "instruction-file",
    InstructionFileSave => "instruction-file-save",
    PutFile => "put-file",
    Link => "link",
    Detach => "detach",
}

pub trait AgentChannel {
    fn dispatch(&mut self, op: AgentOp, fields: Map<String, Value>) -> Result<Value, ChannelError>;
    fn route(&mut self, name: &str, fields: Map<String, Value>) -> Result<Value, ChannelError> {
        self.dispatch(name.parse()?, fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Echo;
    impl AgentChannel for Echo {
        fn dispatch(&mut self, op: AgentOp, _: Map<String, Value>) -> Result<Value, ChannelError> {
            Ok(op.as_str().into())
        }
    }
    #[test]
    fn all_channel_operations_route_by_exact_name() {
        for op in AgentOp::ALL {
            assert_eq!(op.as_str().parse::<AgentOp>(), Ok(op));
            assert_eq!(Echo.route(op.as_str(), Map::new()).unwrap(), op.as_str());
        }
        for name in ["events", "ready", "closed", "SUBMIT", "__proto__"] {
            assert_eq!(Echo.route(name, Map::new()).unwrap_err().code, "unknown-op");
        }
    }
}

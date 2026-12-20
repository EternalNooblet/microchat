use microchat_sdk::*;

struct EchoChat;

impl Plugin for EchoChat {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "echo chat initialized");
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => {
                let input = String::from_utf8_lossy(ctx.input);
                Ok(format!("echo: {input}").into_bytes())
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "echo-chat only supports chat.message/send",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "echo chat shutdown");
    }
}

export_plugin!(
    plugin: EchoChat,
    name: "microchat.echo-chat",
    version: env!("CARGO_PKG_VERSION"),
    description: "Sample chat plugin that echoes user messages",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

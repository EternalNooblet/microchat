use microchat_sdk::*;

struct ContextFixture;

impl Plugin for ContextFixture {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => Ok(format!(
                "session={} message={} invocation={} input={}",
                ctx.session_id,
                ctx.message_id,
                ctx.invocation_id,
                String::from_utf8_lossy(ctx.input)
            )
            .into_bytes()),
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "context fixture only supports chat.message/send",
            )),
        }
    }
}

export_plugin!(
    plugin: ContextFixture,
    name: "microchat.fixture.context",
    version: "1.0.0",
    description: "Fixture that reports invocation routing context",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

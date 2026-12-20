use microchat_sdk::*;

struct AssistantChat;

impl Plugin for AssistantChat {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "assistant chat initialized");
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match (ctx.capability, ctx.method) {
            (CAP_CHAT_MESSAGE, METHOD_CHAT_SEND) => {
                let payload = encode_parts(&[b"local", ctx.input]);
                match ctx
                    .host
                    .call_blocking(ctx.invocation_id, HOST_CAP_MODEL, &payload)
                {
                    Ok(reply) => Ok(reply),
                    Err(e) => Err(PluginError::from(e)),
                }
            }
            _ => Err(PluginError::new(
                STATUS_UNSUPPORTED,
                "assistant-chat only supports chat.message/send",
            )),
        }
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "assistant chat shutdown");
    }
}

export_plugin!(
    plugin: AssistantChat,
    name: "microchat.assistant-chat",
    version: env!("CARGO_PKG_VERSION"),
    description: "Sample chat plugin that calls the host model runtime",
    provided: CAP_CHAT_MESSAGE,
    requested: PERM_MODEL
);

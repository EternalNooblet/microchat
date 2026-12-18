use microchat_sdk::*;

struct PermissionDenied;

impl Plugin for PermissionDenied {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match ctx
            .host
            .call_blocking(ctx.invocation_id, HOST_CAP_MODEL, &encode_parts(&[b"prompt"]))
        {
            Ok(reply) => Ok(reply),
            Err(HostCallError::Host { status, message }) => {
                Err(PluginError::new(
                    status,
                    format!("permission test: {message}"),
                ))
            }
            Err(e) => Err(PluginError::new(STATUS_ERROR, format!("permission test: {e}"))),
        }
    }
}

export_plugin!(
    plugin: PermissionDenied,
    name: "microchat.fixture.permission",
    version: "1.0.0",
    description: "Fixture that calls a host capability it did not request",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

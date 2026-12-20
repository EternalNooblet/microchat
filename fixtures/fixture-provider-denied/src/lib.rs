use microchat_sdk::*;

struct ProviderDenied;

impl Plugin for ProviderDenied {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        match ctx
            .host
            .call_blocking(ctx.invocation_id, HOST_CAP_PROVIDER, &encode_parts(&[b"list"]))
        {
            Ok(reply) => Ok(reply),
            Err(HostCallError::Host { status, message }) => {
                Err(PluginError::new(status, format!("provider permission: {message}")))
            }
            Err(error) => Err(PluginError::new(
                STATUS_ERROR,
                format!("provider permission: {error}"),
            )),
        }
    }
}

export_plugin!(
    plugin: ProviderDenied,
    name: "microchat.fixture.provider-denied",
    version: "1.0.0",
    description: "Fixture that calls the provider broker without providers.call",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

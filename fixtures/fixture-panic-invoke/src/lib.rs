use microchat_sdk::*;

struct PanicInvoke;

impl Plugin for PanicInvoke {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, _ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        panic!("fixture panic in invoke");
    }
}

export_plugin!(
    plugin: PanicInvoke,
    name: "microchat.fixture.panic-invoke",
    version: "1.0.0",
    description: "Fixture that panics inside invoke",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

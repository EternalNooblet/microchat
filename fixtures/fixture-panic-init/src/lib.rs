use microchat_sdk::*;

struct PanicInit;

impl Plugin for PanicInit {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        panic!("fixture panic in init");
    }

    fn invoke(&mut self, _ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        Ok(b"unreachable".to_vec())
    }
}

export_plugin!(
    plugin: PanicInit,
    name: "microchat.fixture.panic-init",
    version: "1.0.0",
    description: "Fixture that panics inside init",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

use microchat_sdk::*;

struct BadAbi;

impl Plugin for BadAbi {
    fn init(_host: &Host, _config: &[u8]) -> Result<Self, String> {
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        Ok(format!("bad-abi:{}", String::from_utf8_lossy(ctx.input)).into_bytes())
    }
}

export_plugin!(
    plugin: BadAbi,
    name: "microchat.fixture.bad-abi",
    version: "1.0.0",
    description: "Fixture with an incompatible ABI version",
    provided: CAP_CHAT_MESSAGE,
    requested: 0,
    abi_version: 999
);

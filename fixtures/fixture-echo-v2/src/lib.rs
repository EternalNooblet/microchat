use microchat_sdk::*;

struct EchoV2;

impl Plugin for EchoV2 {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "echo-v2 initialized");
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        let input = String::from_utf8_lossy(ctx.input);
        ctx.host.log(2, format!("echo-v2:handling:{input}"));
        Ok(format!("echo-v2:{input}").into_bytes())
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "echo-v2 shutdown");
    }
}

export_plugin!(
    plugin: EchoV2,
    name: "microchat.fixture.echo",
    version: "2.0.0",
    description: "Echo fixture version 2",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

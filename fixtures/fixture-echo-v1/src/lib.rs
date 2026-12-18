use microchat_sdk::*;
use std::time::Duration;

struct EchoV1;

impl Plugin for EchoV1 {
    fn init(host: &Host, _config: &[u8]) -> Result<Self, String> {
        host.log(1, "echo-v1 initialized");
        Ok(Self)
    }

    fn invoke(&mut self, ctx: &CallContext<'_>) -> Result<Vec<u8>, PluginError> {
        let input = String::from_utf8_lossy(ctx.input).into_owned();
        if input.starts_with("wait") {
            ctx.host.log(2, "echo-v1:waiting");
            while !ctx.host.is_cancelled(ctx.invocation_id) {
                std::thread::sleep(Duration::from_millis(2));
            }
            return Err(PluginError::cancelled("cancelled by host"));
        }
        if let Some(rest) = input.strip_prefix("delay:") {
            let millis = rest.trim().parse::<u64>().unwrap_or(100);
            ctx.host.log(2, format!("echo-v1:delay:{millis}"));
            std::thread::sleep(Duration::from_millis(millis));
        }
        ctx.host.log(2, format!("echo-v1:handling:{input}"));
        Ok(format!("echo-v1:{input}").into_bytes())
    }

    fn shutdown(&mut self, host: &Host) {
        host.log(1, "echo-v1 shutdown");
    }
}

export_plugin!(
    plugin: EchoV1,
    name: "microchat.fixture.echo",
    version: "1.0.0",
    description: "Echo fixture version 1",
    provided: CAP_CHAT_MESSAGE,
    requested: 0
);

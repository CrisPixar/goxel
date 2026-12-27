//! Starling Tunnel: e4mc-compatible public address for your world.
//!
//! Clean-room client for the public e4mc relay protocol (MIT): QUIC to a
//! relay chosen by broker.e4mc.link, domain assignment over the control
//! stream, one bridged stream per guest to the local server. Friends join
//! the assigned `*.e4mc.link` domain with a vanilla client, no mods.
//!
//! Commands: `/tunnel start [local_port]`, `/tunnel relay <host> [local_port]`,
//! `/tunnel stop`, `/tunnel status`.

mod proto;
mod session;

use mod_api::{
    ClientHost, ClientTickPostEvent, Command, CommandArgumentValue, GuiLayerPlacement, Hooks,
    RegisterClientCommandsEvent, RegisterGuiLayersEvent, RegistrationContext, Text,
};
use session::{Config, Shared, Status};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};

fn shared() -> Arc<Shared> {
    static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
    SHARED.get_or_init(|| Arc::new(Shared::new())).clone()
}

#[derive(Default)]
struct Mod;

/// The integrated server's port when the API exposes an address for it,
/// else the vanilla default. Open the world to LAN first so a local server
/// actually listens; `/tunnel start <port>` overrides.
fn detect_local_port(host: &mut dyn ClientHost) -> u16 {
    if let Some(server) = host.client_session().client_server() {
        if server.integrated_local {
            if let Some(address) = server.address {
                if let Some(port) = address
                    .rsplit(':')
                    .next()
                    .and_then(|p| p.trim_end_matches(']').parse::<u16>().ok())
                {
                    return port;
                }
            }
        }
    }
    25565
}

fn int_arg(invocation: &mod_api::CommandInvocation, name: &str) -> Option<u16> {
    match invocation.argument(name) {
        Some(CommandArgumentValue::Integer(v)) => u16::try_from(*v).ok(),
        _ => None,
    }
}

fn word_arg(invocation: &mod_api::CommandInvocation, name: &str) -> Option<String> {
    match invocation.argument(name) {
        Some(CommandArgumentValue::String(v)) => Some(v.clone()),
        _ => None,
    }
}

#[mod_api::sunrise_mod]
impl Hooks for Mod {
    fn register_client_commands(
        &self,
        _host: &mut dyn ClientHost,
        event: &mut RegisterClientCommandsEvent<'_>,
    ) {
        // The executor closures capture only statics; Mod state that matters
        // (running flag) lives in a process-wide cell beside `shared()`.
        event.commands.push(
            Command::new("tunnel start").executes_client(|host, _| {
                start_command(host, None, None);
                Some(1)
            }),
        );
        event.commands.push(
            Command::new("tunnel start <local_port:integer(1,65535)>").executes_client(
                |host, invocation| {
                    start_command(host, int_arg(invocation, "local_port"), None);
                    Some(1)
                },
            ),
        );
        event.commands.push(
            Command::new("tunnel relay <host:word>").executes_client(|host, invocation| {
                start_command(host, None, word_arg(invocation, "host"));
                Some(1)
            }),
        );
        event.commands.push(
            Command::new("tunnel relay <host:word> <local_port:integer(1,65535)>")
                .executes_client(|host, invocation| {
                    start_command(
                        host,
                        int_arg(invocation, "local_port"),
                        word_arg(invocation, "host"),
                    );
                    Some(1)
                }),
        );
        event.commands.push(
            Command::new("tunnel stop").executes_client(|host, _| {
                shared().stop.store(true, Ordering::SeqCst);
                set_running(false);
                let _ = host.chat_line(Text::literal(
                    "[tunnel] stopped, the public address is closed",
                ));
                Some(1)
            }),
        );
        event.commands.push(
            Command::new("tunnel status").executes_client(|host, _| {
                let status = shared().status.lock().unwrap().clone();
                let guests = shared().guests.load(Ordering::SeqCst);
                let _ = host.chat_line(Text::literal(format!(
                    "[tunnel] {} (guests connected: {guests})",
                    status.label()
                )));
                Some(1)
            }),
        );
    }

    fn client_tick_post(&self, host: &mut dyn ClientHost, _: &mut ClientTickPostEvent) {
        let notices: Vec<String> = shared().notices.lock().unwrap().drain(..).collect();
        for line in notices {
            let _ = host.chat_line(Text::literal(line));
        }
        if matches!(*shared().status.lock().unwrap(), Status::Idle) {
            set_running(false);
        }
    }

    fn register_gui_layers(&self, _: &RegistrationContext, event: &mut RegisterGuiLayersEvent<'_>) {
        event.layers.register(
            "starling_tunnel:status".into(),
            GuiLayerPlacement::Above("minecraft:hotbar".into()),
            Box::new(|_host, draw| {
                let status = shared().status.lock().unwrap().clone();
                if matches!(status, Status::Idle) {
                    return;
                }
                let color = match status {
                    Status::Online { .. } => 0xFF55_FF55,
                    Status::Failed(_) => 0xFFFF_5555,
                    _ => 0xFFFF_FF55,
                };
                draw.text_scaled(&status.label(), [8.0, 20.0], 0.75, color, true);
            }),
        );
    }
}

fn running_cell() -> &'static Mutex<bool> {
    static RUNNING: OnceLock<Mutex<bool>> = OnceLock::new();
    RUNNING.get_or_init(|| Mutex::new(false))
}

fn set_running(value: bool) {
    *running_cell().lock().unwrap() = value;
}

fn start_command(host: &mut dyn ClientHost, local_port: Option<u16>, relay: Option<String>) {
    if *running_cell().lock().unwrap() {
        let _ = host.chat_line(Text::literal("[tunnel] already running, /tunnel status"));
        return;
    }
    let port = local_port.unwrap_or_else(|| detect_local_port(host));
    set_running(true);
    let _ = host.chat_line(Text::literal(format!(
        "[tunnel] publishing local port {port} through e4mc relay... (open the world to LAN first if guests cannot connect)"
    )));
    session::start(
        shared(),
        Config {
            local_port: port,
            relay_host: relay,
            relay_port: proto::FALLBACK_RELAY_PORT,
        },
    );
}

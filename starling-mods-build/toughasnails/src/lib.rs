//! Tough As Nails native stage for Starling/Horizon.
//!
//! Server-authoritative thirst + body temperature (see `logic.rs` for the
//! pure rules), drinking from bottles/canteens/juices, dirty-water poison
//! rolls, extreme-temperature and thirst damage, and a client HUD (thirst
//! bar + temperature indicator) fed by the `toughasnails:state` sync
//! payload / shared state in single-player.
//!
//! State storage: per-entity map for now. The attachment registration
//! (`toughasnails:survival`, serialize+sync codecs) is the intended home;
//! the map keeps the same `Survival` value so swapping the store does not
//! change the rules. Block menus (purifier/thermoregulator/gauge/collector)
//! have their state machines in `logic.rs`; their block-entity/menu Part
//! wiring is not done yet (see PORTING.md).

pub mod logic;

use std::collections::HashMap;
use std::sync::Mutex;

use logic::{Environment, Survival};
use mod_api::{
    ClientHost, ClientPacketEvent, EntityTickPostEvent, GuiLayerPlacement, Hooks, Host, HostSide,
    LivingEntityUseItemFinishEvent, RegisterGuiLayersEvent, RegistrationContext,
};

static STATES: Mutex<Option<HashMap<u32, Survival>>> = Mutex::new(None);
static CLIENT_STATE: Mutex<Survival> = Mutex::new(Survival {
    thirst: logic::THIRST_MAX,
    hydration: 5.0,
    exhaustion: 0.0,
    temperature: 0,
    temp_progress: 0.0,
    damage_cooldown: 0,
});

fn with_state<R>(entity: u32, f: impl FnOnce(&mut Survival) -> R) -> R {
    let mut guard = STATES.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    f(map.entry(entity).or_default())
}

#[derive(Default)]
struct Mod;

#[mod_api::sunrise_mod]
impl Hooks for Mod {
    /// Server tick per player: drain thirst, drift temperature, damage at
    /// the extremes. Environment sampling is dimension + altitude for now;
    /// biome/block/armour sampling plugs into the same `Environment`.
    fn entity_tick_post(&self, host: HostSide<'_>, event: &mut EntityTickPostEvent<'_>) {
        if event.kind != "minecraft:player" {
            return;
        }
        let HostSide::Server(host) = host else {
            return;
        };
        let y = host
            .entity(event.entity)
            .and_then(|entity| entity.position(host))
            .map(|pos| pos[1])
            .unwrap_or(64.0);
        let env = Environment {
            y,
            nether: event.dimension == "minecraft:the_nether",
            end: event.dimension == "minecraft:the_end",
            ..Environment::default()
        };
        let outcome = with_state(event.entity, |state| logic::tick(state, &env, 1));
        if outcome.thirst_damage || outcome.heat_damage || outcome.cold_damage {
            if let Some(entity) = host.entity(event.entity) {
                if outcome.thirst_damage {
                    let _ = entity.hurt(host, "toughasnails:thirst", 1.0, None, None);
                }
                if outcome.heat_damage {
                    let _ = entity.hurt(host, "toughasnails:hyperthermia", 1.0, None, None);
                }
                if outcome.cold_damage {
                    let _ = entity.hurt(host, "minecraft:freeze", 1.0, None, None);
                }
            }
        }
        if outcome.thirst_changed || outcome.temperature_changed {
            let state = with_state(event.entity, |state| *state);
            *CLIENT_STATE.lock().unwrap() = state;
        }
    }

    /// Drinking: a finished use of a drink item restores thirst.
    fn living_entity_use_item_finish(
        &self,
        host: HostSide<'_>,
        event: &mut LivingEntityUseItemFinishEvent<'_>,
    ) {
        let HostSide::Server(host) = host else {
            return;
        };
        let Some(entity) = event.entity else {
            return;
        };
        let host_ref: &dyn Host = host;
        // Resolve the item's registry id by position: item_keys() and the
        // minecraft:item registry entries share registration order. (The
        // newer ItemIdLookup helper is not in the published SDK build.)
        let keys = host_ref.item_keys();
        let Some(index) = keys.iter().position(|k| *k == event.stack.item()) else { return };
        let mut item_id: Option<String> = None;
        let mut seen = 0usize;
        let _ = host_ref.visit_registry_entries("minecraft:item", &mut |id| {
            if seen == index {
                item_id = Some(id.to_owned());
                return std::ops::ControlFlow::Break(());
            }
            seen += 1;
            std::ops::ControlFlow::Continue(())
        });
        let Some(item_id) = item_id else { return };
        let Some(drink) = logic::drink_for(&item_id) else {
            return;
        };
        let roll = ((entity.unsigned_abs() * 2654435761) % 1000) as f32 / 1000.0;
        with_state(entity as u32, |state| {
            let _ = logic::drink(state, drink, roll);
            *CLIENT_STATE.lock().unwrap() = *state;
        });
    }

    /// Client: receive HUD state sync from a Sunrise server.
    fn client_packet(&self, _host: &mut dyn ClientHost, event: &mut ClientPacketEvent<'_>) {
        if let Some(payload) = &event.packet.custom_payload {
            if payload.channel == logic::sync::CHANNEL_STATE {
                if let Some(state) = logic::sync::decode_state(payload.data) {
                    *CLIENT_STATE.lock().unwrap() = state;
                }
            }
        }
    }

    /// HUD: thirst bar above the hotbar, temperature pip beside it.
    fn register_gui_layers(
        &self,
        _: &RegistrationContext,
        event: &mut RegisterGuiLayersEvent<'_>,
    ) {
        event.layers.register(
            "toughasnails:survival".into(),
            GuiLayerPlacement::Above("minecraft:hotbar".into()),
            Box::new(|_host, draw| {
                let state = *CLIENT_STATE.lock().unwrap();
                let [w, h] = draw.size();
                let x = w / 2.0 + 10.0;
                let y = h - 49.0;
                draw.fill([x, y, 81.0, 5.0], 0xFF20_2020);
                let filled = (state.thirst / logic::THIRST_MAX).clamp(0.0, 1.0) * 81.0;
                draw.fill([x, y, filled, 5.0], 0xFF2E_7CD6);
                let t = state.temperature;
                let colour = if t <= -6 {
                    0xFF7C_C4FF
                } else if t < 0 {
                    0xFFB3_E5FC
                } else if t == 0 {
                    0xFFC8_E6C9
                } else if t < 6 {
                    0xFFFF_E082
                } else {
                    0xFFFF_7043
                };
                draw.fill([x + 85.0, y, 9.0, 5.0], colour);
            }),
        );
    }
}

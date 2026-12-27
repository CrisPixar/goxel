//! Pure Tough As Nails gameplay logic: thirst, body temperature, drinking,
//! water purification and the client<->server sync codec.
//!
//! No game types here on purpose: hooks in `lib.rs` translate between the
//! Sunrise mod API and these plain values, so every rule is unit-testable
//! without the game. Numbers come from the original mod's data tags
//! (hydration/poison_chance/heating/cooling) and from the well-known TAN
//! balance: thirst 0..=20 like hunger, temperature levels -12..=12 with
//! 0 comfortable, extremes damage the player.

/// Thirst is a 0..=20 scale, like hunger. 20 = fully hydrated.
pub const THIRST_MAX: f32 = 20.0;
/// Body temperature level: -12 (freezing) ..= 12 (burning), 0 comfortable.
/// Damage starts beyond +/-9, like the original's hyper/hypothermia.
pub const TEMP_MIN: i32 = -12;
pub const TEMP_MAX: i32 = 12;
pub const TEMP_DAMAGE_AT: i32 = 10;

/// Per-player survival state kept in an attachment (server authoritative)
/// and mirrored to the client for the HUD.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Survival {
    pub thirst: f32,
    /// Hidden hydration reserve, drained before thirst (like saturation).
    pub hydration: f32,
    /// Exhaustion accumulator; every 4.0 costs 1 hydration/thirst.
    pub exhaustion: f32,
    /// Body temperature level, TEMP_MIN..=TEMP_MAX.
    pub temperature: i32,
    /// Fractional progress toward the next temperature level.
    pub temp_progress: f32,
    /// Ticks until the next thirst/temperature damage may apply.
    pub damage_cooldown: u32,
}

impl Default for Survival {
    fn default() -> Self {
        Self {
            thirst: THIRST_MAX,
            hydration: 5.0,
            exhaustion: 0.0,
            temperature: 0,
            temp_progress: 0.0,
            damage_cooldown: 0,
        }
    }
}

/// What one server tick (or a batch of ticks) did to the player; the hook
/// layer turns these flags into damage/effects through the host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TickOutcome {
    /// Apply 1 point of thirst damage now.
    pub thirst_damage: bool,
    /// Apply 1 point of hyperthermia damage now.
    pub heat_damage: bool,
    /// Apply 1 point of hypothermia (freezing) damage now.
    pub cold_damage: bool,
    /// Thirst level changed enough that the client HUD should resync.
    pub thirst_changed: bool,
    pub temperature_changed: bool,
}

/// Environment sample around the player, gathered by the hook layer.
#[derive(Clone, Copy, Debug)]
pub struct Environment {
    /// Biome base temperature (vanilla: desert ~2.0, plains 0.8, snow -0.5).
    pub biome_temperature: f32,
    /// Player Y level; high altitude cools, deep underground warms slightly.
    pub y: f64,
    /// Heating blocks nearby (fire, campfire, lava, magma, lantern...).
    pub heating_blocks: u32,
    /// Cooling blocks nearby (ice, soul fire, powder snow...).
    pub cooling_blocks: u32,
    /// Wool armour pieces worn (heating_armor tag), 0..=4.
    pub wool_pieces: u32,
    /// Leaf armour pieces worn (cooling_armor tag), 0..=4.
    pub leaf_pieces: u32,
    /// Player is in water / rain.
    pub wet: bool,
    /// Player is sprinting or otherwise exerting (warms up, drains thirst).
    pub exerting: bool,
    /// Dimension is the Nether (hot) / the End (cold-ish neutral).
    pub nether: bool,
    pub end: bool,
}

impl Default for Environment {
    fn default() -> Self {
        Self {
            biome_temperature: 0.8,
            y: 64.0,
            heating_blocks: 0,
            cooling_blocks: 0,
            wool_pieces: 0,
            leaf_pieces: 0,
            wet: false,
            exerting: false,
            nether: false,
            end: false,
        }
    }
}

/// The temperature level the environment pushes the body toward.
pub fn target_temperature(env: &Environment) -> i32 {
    let mut target = if env.nether {
        9.0
    } else if env.end {
        -2.0
    } else {
        // Plains (0.8) -> 0, desert (2.0) -> +8, snowy (-0.5) -> -9.
        (env.biome_temperature - 0.8) * 6.5
    };
    // Altitude: above y=120 it gets cold fast; caves are mild.
    if env.y > 120.0 {
        target -= ((env.y - 120.0) / 18.0).min(6.0) as f32;
    } else if env.y < 0.0 {
        target += 1.0;
    }
    target += (env.heating_blocks.min(4) as f32) * 2.0;
    target -= (env.cooling_blocks.min(4) as f32) * 2.0;
    target += env.wool_pieces.min(4) as f32 * 1.5;
    target -= env.leaf_pieces.min(4) as f32 * 1.5;
    if env.wet {
        target -= 2.0;
    }
    if env.exerting {
        target += 1.0;
    }
    (target.round() as i32).clamp(TEMP_MIN, TEMP_MAX)
}

/// Add exhaustion (sprinting, jumping, fighting, hot biome...). Every full
/// 4.0 drains 1 hydration, then 1 thirst, mirroring vanilla hunger.
pub fn add_exhaustion(state: &mut Survival, amount: f32) -> bool {
    if amount <= 0.0 {
        return false;
    }
    state.exhaustion += amount;
    let mut changed = false;
    while state.exhaustion >= 4.0 {
        state.exhaustion -= 4.0;
        if state.hydration > 0.0 {
            state.hydration = (state.hydration - 1.0).max(0.0);
        } else if state.thirst > 0.0 {
            state.thirst = (state.thirst - 1.0).max(0.0);
            changed = true;
        }
    }
    changed
}

/// Advance survival state by `ticks` server ticks in `env`.
/// Temperature moves one level per ~10 s toward the target (faster when the
/// gap is large); thirst drains slowly on its own and faster when hot.
pub fn tick(state: &mut Survival, env: &Environment, ticks: u32) -> TickOutcome {
    let mut out = TickOutcome::default();
    if ticks == 0 {
        return out;
    }
    // Passive thirst drain: exhaustion trickle, doubled in real heat.
    let heat = state.temperature >= 6 || env.nether;
    let rate = if heat { 0.004 } else { 0.002 };
    if add_exhaustion(state, rate * ticks as f32) {
        out.thirst_changed = true;
    }
    if env.exerting && add_exhaustion(state, 0.01 * ticks as f32) {
        out.thirst_changed = true;
    }

    // Temperature drift toward the environment target.
    let target = target_temperature(env);
    if target != state.temperature {
        let gap = (target - state.temperature).abs() as f32;
        // One level per 200 ticks at gap 1, quicker for big gaps.
        state.temp_progress += ticks as f32 * (0.5 + gap * 0.5) / 200.0;
        while state.temp_progress >= 1.0 && state.temperature != target {
            state.temp_progress -= 1.0;
            state.temperature += (target - state.temperature).signum();
            out.temperature_changed = true;
        }
        if state.temperature == target {
            state.temp_progress = 0.0;
        }
    } else {
        state.temp_progress = 0.0;
    }

    // Damage at the extremes / empty thirst, at most once per second.
    state.damage_cooldown = state.damage_cooldown.saturating_sub(ticks);
    if state.damage_cooldown == 0 {
        if state.thirst <= 0.0 {
            out.thirst_damage = true;
        }
        if state.temperature >= TEMP_DAMAGE_AT {
            out.heat_damage = true;
        }
        if state.temperature <= -TEMP_DAMAGE_AT {
            out.cold_damage = true;
        }
        if out.thirst_damage || out.heat_damage || out.cold_damage {
            state.damage_cooldown = 20;
        }
    }
    out
}

/// A drink definition resolved from the original's hydration/poison tags.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Drink {
    /// Thirst points restored (tag value / 10: 100 hydration = 10 points).
    pub thirst: f32,
    /// Hydration reserve restored.
    pub hydration: f32,
    /// 0.0..=1.0 chance of the thirst/poison effect (dirty water).
    pub poison_chance: f32,
}

/// Hydration for an item id, from data/toughasnails/tags/item/hydration/*.
/// Returns None for items that are not drinks.
pub fn drink_for(item_id: &str) -> Option<Drink> {
    let (hydration_tag, poison) = match item_id {
        // 100 hydration
        "toughasnails:cactus_juice" => (100, 0.0),
        // 90 / 80 / 70 purified canteens and bottle (clean water)
        "toughasnails:purified_water_bottle" => (80, 0.0),
        id if id.starts_with("toughasnails:") && id.ends_with("_purified_water_canteen") => {
            (70, 0.0)
        }
        // 60 / 50 juices
        "toughasnails:pumpkin_juice" => (60, 0.0),
        "toughasnails:melon_juice" => (50, 0.0),
        // 40: plain (unpurified) canteens and vanilla potion bottles
        "minecraft:potion" => (40, 0.0),
        id if id.starts_with("toughasnails:") && id.ends_with("_dirty_water_canteen") => {
            (10, 0.75)
        }
        id if id.starts_with("toughasnails:") && id.ends_with("_water_canteen") => (40, 0.25),
        // 30
        "minecraft:milk_bucket" => (30, 0.0),
        "toughasnails:apple_juice" => (30, 0.0),
        // 20 juices
        "toughasnails:chorus_fruit_juice"
        | "toughasnails:glow_berry_juice"
        | "toughasnails:sweet_berry_juice" => (20, 0.0),
        // 10: dirty water, high poison chance
        "toughasnails:dirty_water_bottle" => (10, 0.75),
        _ => return None,
    };
    let thirst = hydration_tag as f32 / 10.0;
    Some(Drink {
        thirst,
        hydration: thirst * 0.6,
        poison_chance: poison,
    })
}

/// What drinking did; the hook layer applies the poison effect if rolled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrinkOutcome {
    pub thirst_before: f32,
    pub thirst_after: f32,
    /// True when the poison roll (against `roll`, 0.0..1.0) succeeded.
    pub poisoned: bool,
}

pub fn drink(state: &mut Survival, drink: Drink, roll: f32) -> DrinkOutcome {
    let before = state.thirst;
    state.thirst = (state.thirst + drink.thirst).min(THIRST_MAX);
    state.hydration = (state.hydration + drink.hydration).min(state.thirst);
    DrinkOutcome {
        thirst_before: before,
        thirst_after: state.thirst,
        poisoned: roll < drink.poison_chance,
    }
}

/// Drinking straight from a water block by hand: small gain, dirty.
pub fn drink_from_world(state: &mut Survival, roll: f32) -> DrinkOutcome {
    drink(
        state,
        Drink {
            thirst: 2.0,
            hydration: 0.5,
            poison_chance: 0.5,
        },
        roll,
    )
}

/// Canteen capacity by material (drinks per fill), original balance.
pub fn canteen_capacity(item_id: &str) -> Option<u32> {
    let material = item_id
        .strip_prefix("toughasnails:")?
        .trim_start_matches("empty_")
        .split('_')
        .next()?;
    if !item_id.contains("canteen") {
        return None;
    }
    Some(match material {
        "leather" => 3,
        "copper" => 4,
        "iron" => 5,
        "gold" => 5,
        "diamond" => 6,
        "netherite" => 8,
        _ => return None,
    })
}

/// Water purifier: dirty water + fuel (charcoal) -> purified, over time.
/// Pure state machine; the block-entity/menu wiring feeds it ticks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Purifier {
    pub dirty: u32,
    pub purified: u32,
    pub fuel: u32,
    /// Ticks of progress on the current bottle.
    pub progress: u32,
}

pub const PURIFY_TICKS: u32 = 200; // 10 seconds per bottle
pub const PURIFIER_MAX: u32 = 3;

impl Purifier {
    /// Start/continue purifying. Returns true when a bottle finished.
    pub fn tick(&mut self, ticks: u32) -> bool {
        if self.dirty == 0 || self.fuel == 0 || self.purified >= PURIFIER_MAX {
            self.progress = 0;
            return false;
        }
        self.progress += ticks;
        if self.progress >= PURIFY_TICKS {
            self.progress = 0;
            self.dirty -= 1;
            self.fuel -= 1;
            self.purified += 1;
            return true;
        }
        false
    }
}

/// Thermoregulator: burns heating/cooling fuel to push nearby players'
/// target temperature toward comfort. Returns the adjustment to apply to
/// `target_temperature` for a player in range.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Thermoregulator {
    pub heating_fuel: u32,
    pub cooling_fuel: u32,
    pub burn_ticks_left: u32,
    pub mode: ThermoMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThermoMode {
    #[default]
    Off,
    Heating,
    Cooling,
}

pub const THERMO_FUEL_TICKS: u32 = 1200; // 60 s per fuel item
pub const THERMO_RANGE: f64 = 8.0;

impl Thermoregulator {
    pub fn tick(&mut self, ticks: u32) {
        if self.mode == ThermoMode::Off {
            return;
        }
        let mut left = ticks;
        while left > 0 {
            if self.burn_ticks_left == 0 {
                let fuel = match self.mode {
                    ThermoMode::Heating => &mut self.heating_fuel,
                    ThermoMode::Cooling => &mut self.cooling_fuel,
                    ThermoMode::Off => unreachable!(),
                };
                if *fuel == 0 {
                    self.mode = ThermoMode::Off;
                    return;
                }
                *fuel -= 1;
                self.burn_ticks_left = THERMO_FUEL_TICKS;
            }
            let used = left.min(self.burn_ticks_left);
            self.burn_ticks_left -= used;
            left -= used;
        }
    }

    /// Temperature adjustment for a player `distance` blocks away.
    pub fn adjustment(&self, distance: f64) -> i32 {
        if distance > THERMO_RANGE || self.burn_ticks_left == 0 {
            return 0;
        }
        match self.mode {
            ThermoMode::Heating => 4,
            ThermoMode::Cooling => -4,
            ThermoMode::Off => 0,
        }
    }
}

/// Rain collector: fills with dirty water while it rains under open sky.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RainCollector {
    /// 0..=3 bottles worth.
    pub level: u32,
    pub fill_progress: u32,
}

pub const RAIN_FILL_TICKS: u32 = 600; // 30 s of rain per level

impl RainCollector {
    pub fn tick(&mut self, raining: bool, open_sky: bool, ticks: u32) {
        if !raining || !open_sky || self.level >= 3 {
            return;
        }
        self.fill_progress += ticks;
        while self.fill_progress >= RAIN_FILL_TICKS && self.level < 3 {
            self.fill_progress -= RAIN_FILL_TICKS;
            self.level += 1;
        }
    }
}

/// Sync payload codec (server -> client HUD state, client -> server
/// drink-from-world request). Tiny fixed-size frames, versioned.
pub mod sync {
    use super::Survival;

    pub const CHANNEL_STATE: &str = "toughasnails:state";
    pub const CHANNEL_DRINK_WORLD: &str = "toughasnails:drink_world";
    const VERSION: u8 = 1;

    /// [version, thirst*2, hydration*2, temperature+12]
    pub fn encode_state(state: &Survival) -> [u8; 4] {
        [
            VERSION,
            (state.thirst.clamp(0.0, 20.0) * 2.0).round() as u8,
            (state.hydration.clamp(0.0, 20.0) * 2.0).round() as u8,
            (state.temperature.clamp(-12, 12) + 12) as u8,
        ]
    }

    pub fn decode_state(bytes: &[u8]) -> Option<Survival> {
        if bytes.len() != 4 || bytes[0] != VERSION {
            return None;
        }
        Some(Survival {
            thirst: bytes[1] as f32 / 2.0,
            hydration: bytes[2] as f32 / 2.0,
            temperature: bytes[3] as i32 - 12,
            ..Survival::default()
        })
    }

    pub fn encode_drink_world() -> [u8; 1] {
        [VERSION]
    }

    pub fn is_drink_world(bytes: &[u8]) -> bool {
        bytes == [VERSION]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thirst_drains_and_damages_at_zero() {
        let mut s = Survival {
            thirst: 0.0,
            hydration: 0.0,
            ..Default::default()
        };
        let out = tick(&mut s, &Environment::default(), 20);
        assert!(out.thirst_damage);
        // Cooldown: next immediate tick does not damage again.
        let out = tick(&mut s, &Environment::default(), 1);
        assert!(!out.thirst_damage);
    }

    #[test]
    fn exhaustion_drains_hydration_before_thirst() {
        let mut s = Survival::default();
        add_exhaustion(&mut s, 4.0);
        assert_eq!(s.hydration, 4.0);
        assert_eq!(s.thirst, 20.0);
        s.hydration = 0.0;
        add_exhaustion(&mut s, 8.0);
        assert_eq!(s.thirst, 18.0);
    }

    #[test]
    fn desert_heats_snow_cools_armour_offsets() {
        let desert = Environment {
            biome_temperature: 2.0,
            ..Default::default()
        };
        assert!(target_temperature(&desert) >= 8);
        let desert_leaf = Environment {
            leaf_pieces: 4,
            ..desert
        };
        assert!(target_temperature(&desert_leaf) < target_temperature(&desert));
        let snow = Environment {
            biome_temperature: -0.5,
            ..Default::default()
        };
        assert!(target_temperature(&snow) <= -8);
        let snow_wool_fire = Environment {
            wool_pieces: 4,
            heating_blocks: 2,
            ..snow
        };
        assert!(target_temperature(&snow_wool_fire) > target_temperature(&snow));
    }

    #[test]
    fn temperature_drifts_and_damages_at_extreme() {
        let mut s = Survival::default();
        let nether = Environment {
            nether: true,
            heating_blocks: 4,
            ..Default::default()
        };
        for _ in 0..200 {
            tick(&mut s, &nether, 20);
        }
        assert!(s.temperature >= TEMP_DAMAGE_AT);
        let out = tick(&mut s, &nether, 20);
        assert!(out.heat_damage);
    }

    #[test]
    fn drinks_from_tags_restore_and_dirty_poisons() {
        let juice = drink_for("toughasnails:cactus_juice").unwrap();
        assert_eq!(juice.thirst, 10.0);
        assert_eq!(juice.poison_chance, 0.0);
        let dirty = drink_for("toughasnails:iron_dirty_water_canteen").unwrap();
        assert_eq!(dirty.thirst, 1.0);
        assert!(dirty.poison_chance > 0.5);
        assert!(drink_for("minecraft:stone").is_none());
        let mut s = Survival {
            thirst: 5.0,
            ..Default::default()
        };
        let out = drink(&mut s, dirty, 0.1);
        assert!(out.poisoned);
        assert_eq!(s.thirst, 6.0);
        let out = drink(&mut s, juice, 0.99);
        assert!(!out.poisoned);
        assert_eq!(s.thirst, 16.0);
    }

    #[test]
    fn canteen_capacities_by_material() {
        assert_eq!(canteen_capacity("toughasnails:empty_leather_canteen"), Some(3));
        assert_eq!(canteen_capacity("toughasnails:netherite_water_canteen"), Some(8));
        assert_eq!(canteen_capacity("minecraft:bucket"), None);
    }

    #[test]
    fn purifier_needs_dirty_and_fuel() {
        let mut p = Purifier {
            dirty: 1,
            fuel: 1,
            ..Default::default()
        };
        assert!(!p.tick(PURIFY_TICKS - 1));
        assert!(p.tick(1));
        assert_eq!(p.purified, 1);
        assert_eq!(p.dirty, 0);
        let mut dry = Purifier::default();
        assert!(!dry.tick(10_000));
    }

    #[test]
    fn thermoregulator_burns_fuel_and_adjusts() {
        let mut t = Thermoregulator {
            heating_fuel: 1,
            mode: ThermoMode::Heating,
            ..Default::default()
        };
        t.tick(1);
        assert_eq!(t.adjustment(4.0), 4);
        assert_eq!(t.adjustment(20.0), 0);
        t.tick(THERMO_FUEL_TICKS);
        assert_eq!(t.mode, ThermoMode::Off);
        assert_eq!(t.adjustment(4.0), 0);
    }

    #[test]
    fn rain_collector_fills_only_in_rain() {
        let mut r = RainCollector::default();
        r.tick(false, true, 10_000);
        assert_eq!(r.level, 0);
        r.tick(true, true, RAIN_FILL_TICKS * 2);
        assert_eq!(r.level, 2);
    }

    #[test]
    fn sync_codec_roundtrip() {
        let s = Survival {
            thirst: 13.5,
            hydration: 4.0,
            temperature: -7,
            ..Default::default()
        };
        let decoded = sync::decode_state(&sync::encode_state(&s)).unwrap();
        assert_eq!(decoded.thirst, 13.5);
        assert_eq!(decoded.temperature, -7);
        assert!(sync::decode_state(&[9, 0, 0, 0]).is_none());
        assert!(sync::is_drink_world(&sync::encode_drink_world()));
    }
}

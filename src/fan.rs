//! Maps the level that Home Assistant and the console use (0-100 %) to the
//! PWM duty cycle, runs the start phase from standstill, and keeps the level
//! across reboots in NVS.

use std::time::{Duration, Instant};

use esp_idf_svc::hal::ledc::LedcDriver;
use esp_idf_svc::nvs::{EspNvs, NvsDefault};
use esp_idf_svc::sys::EspError;

/// PWM duty for level 1 %. A running fan holds 3 %, but only starts from
/// standstill above 5 % (measured), hence the start phase below.
pub const MIN_DUTY_PERCENT: f32 = 3.0;
/// PWM duty for level 100 %. Caps the fan at about 1130 rpm, enough for
/// 120 m³/h with 5 fans of 77 m³/h each.
pub const MAX_DUTY_PERCENT: f32 = 30.0;
/// Duty that reliably starts the fan from standstill.
const START_DUTY_PERCENT: f32 = 6.0;
/// The fan's own start routine spins it up to about 1100 rpm within 5 s,
/// whatever the duty. Dropping below 4 % earlier stops it again.
const START_TIME: Duration = Duration::from_secs(5);
/// After the start routine, the fan settles slowly from about 1100 rpm.
/// For targets below that, 3 % for a while pulls it down faster.
const DIP_DUTY_PERCENT: f32 = 3.0;
const DIP_TIME: Duration = Duration::from_secs(3);
/// Targets at or above this duty skip the dip, their speed is close to the
/// start peak anyway.
const DIP_BELOW_DUTY_PERCENT: f32 = 25.0;
/// Level after "on" when no earlier level is stored.
const DEFAULT_LEVEL: u8 = 50;
/// Set to `true` if the PWM pin drives the fans through an inverting transistor.
const PWM_INVERTED: bool = false;

const NVS_LEVEL: &str = "level";
const NVS_LAST_ON: &str = "last_on";

pub struct Fan<'d> {
    pwm: LedcDriver<'d>,
    nvs: Option<EspNvs<NvsDefault>>,
    /// 0 means off.
    level: u8,
    /// Level that "on" restores. Never 0.
    last_on: u8,
    /// Raw duty set with the `duty` console command, bypassing the curve.
    raw_duty: Option<f32>,
    /// When the current start from standstill began.
    start: Option<Instant>,
    /// PWM register value last written, to skip redundant writes.
    written: Option<u32>,
}

impl<'d> Fan<'d> {
    /// Restores the level stored in NVS and applies it, with a start phase.
    pub fn new(pwm: LedcDriver<'d>, nvs: Option<EspNvs<NvsDefault>>) -> Result<Self, EspError> {
        let read = |key| {
            nvs.as_ref()
                .and_then(|nvs| nvs.get_u8(key).ok().flatten())
                .filter(|value| *value <= 100)
        };
        let level = read(NVS_LEVEL).unwrap_or(DEFAULT_LEVEL);
        let last_on = read(NVS_LAST_ON).filter(|v| *v > 0).unwrap_or(DEFAULT_LEVEL);

        let mut fan = Self {
            pwm,
            nvs,
            level,
            last_on,
            raw_duty: None,
            start: (level > 0).then(Instant::now),
            written: None,
        };
        fan.apply()?;
        Ok(fan)
    }

    pub fn level(&self) -> u8 {
        self.level
    }

    pub fn is_on(&self) -> bool {
        self.level > 0
    }

    pub fn raw_duty(&self) -> Option<f32> {
        self.raw_duty
    }

    /// True while the start phase overrides the level's duty.
    pub fn is_starting(&self) -> bool {
        self.raw_duty.is_none() && self.start_phase_duty().is_some()
    }

    /// Duty cycle currently on the pin, in percent.
    pub fn duty_percent(&self) -> f32 {
        if let Some(duty) = self.raw_duty {
            return duty;
        }
        self.start_phase_duty().unwrap_or_else(|| level_to_duty(self.level))
    }

    /// Sets the level (0-100 %) and stores it. Clears a raw duty override.
    /// Starting from standstill runs the start phase first.
    pub fn set_level(&mut self, level: u8) -> Result<(), EspError> {
        let level = level.min(100);
        if level == 0 {
            self.start = None;
        } else if !self.is_spinning() {
            self.start = Some(Instant::now());
        }
        // A start phase in progress keeps running with the new target.
        self.level = level;
        if level > 0 {
            self.last_on = level;
        }
        self.raw_duty = None;
        self.store();
        self.apply()
    }

    pub fn turn_on(&mut self) -> Result<(), EspError> {
        self.set_level(self.last_on)
    }

    pub fn turn_off(&mut self) -> Result<(), EspError> {
        self.set_level(0)
    }

    /// Advances the start phase. Call regularly from the main loop.
    pub fn tick(&mut self) -> Result<(), EspError> {
        if self.start.is_some() && self.start_phase_duty().is_none() {
            self.start = None;
        }
        self.apply()
    }

    /// Sets the PWM duty directly, for measurements. Not stored.
    pub fn set_raw_duty(&mut self, percent: f32) -> Result<(), EspError> {
        self.raw_duty = Some(percent.clamp(0.0, 100.0));
        self.start = None;
        self.apply()
    }

    /// Sets the raw PWM register value (0..=max_counts), for measurements.
    pub fn set_raw_counts(&mut self, counts: u32) -> Result<(), EspError> {
        let max = self.pwm.get_max_duty();
        self.set_raw_duty(counts.min(max) as f32 * 100.0 / max as f32)
    }

    /// Current PWM register value.
    pub fn counts(&self) -> u32 {
        (self.pwm.get_max_duty() as f32 * self.duty_percent() / 100.0).round() as u32
    }

    pub fn max_counts(&self) -> u32 {
        self.pwm.get_max_duty()
    }

    /// Whether the fan can be assumed to turn, so lower duties hold it.
    fn is_spinning(&self) -> bool {
        match self.raw_duty {
            Some(duty) => duty >= START_DUTY_PERCENT,
            None => self.level > 0,
        }
    }

    /// Duty of the start phase at this moment, or `None` once it is over.
    fn start_phase_duty(&self) -> Option<f32> {
        let elapsed = self.start?.elapsed();
        if elapsed < START_TIME {
            return Some(START_DUTY_PERCENT);
        }
        let target = level_to_duty(self.level);
        if target < DIP_BELOW_DUTY_PERCENT && elapsed < START_TIME + DIP_TIME {
            return Some(DIP_DUTY_PERCENT.min(target));
        }
        None
    }

    fn apply(&mut self) -> Result<(), EspError> {
        let max = self.pwm.get_max_duty();
        let mut duty = (max as f32 * self.duty_percent() / 100.0).round() as u32;
        if PWM_INVERTED {
            duty = max - duty;
        }
        if self.written != Some(duty) {
            self.pwm.set_duty(duty)?;
            self.written = Some(duty);
        }
        Ok(())
    }

    fn store(&mut self) {
        let Some(nvs) = &self.nvs else { return };
        // Skip unchanged values to spare the flash.
        for (key, value) in [(NVS_LEVEL, self.level), (NVS_LAST_ON, self.last_on)] {
            if nvs.get_u8(key).ok().flatten() != Some(value) {
                if let Err(err) = nvs.set_u8(key, value) {
                    log::warn!("storing {key} failed: {err}");
                }
            }
        }
    }
}

/// Level 0 is off. Levels 1-100 map linearly to MIN_DUTY_PERCENT-MAX_DUTY_PERCENT.
pub fn level_to_duty(level: u8) -> f32 {
    match level.min(100) {
        0 => 0.0,
        level => {
            MIN_DUTY_PERCENT
                + (MAX_DUTY_PERCENT - MIN_DUTY_PERCENT) * (level - 1) as f32 / 99.0
        }
    }
}

use serde::{Deserialize, Deserializer, Serialize};

/// A value in 0..=100. The bound is checked when the value is made.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(transparent)]
pub struct Percent(u8);

impl Percent {
    pub fn new(value: u8) -> Option<Self> {
        (value <= 100).then_some(Self(value))
    }

    pub fn clamped(value: i64) -> Self {
        Self(value.clamp(0, 100) as u8)
    }

    /// From a level in 0.0..=1.0. NaN is 0.
    pub fn from_level(level: f64) -> Self {
        Self((level.clamp(0.0, 1.0) * 100.0).round() as u8)
    }

    pub fn get(self) -> u8 {
        self.0
    }

    pub fn level(self) -> f64 {
        f64::from(self.0) / 100.0
    }
}

impl<'de> Deserialize<'de> for Percent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = u8::deserialize(deserializer)?;
        Self::new(value).ok_or_else(|| {
            serde::de::Error::invalid_value(
                serde::de::Unexpected::Unsigned(value.into()),
                &"a percentage in 0..=100",
            )
        })
    }
}

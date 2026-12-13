//! Picture rotation and mirroring: what the phone suggests and what the user may force
//! instead.
//!
//! Phones send frames as the camera sensor delivers them (landscape, in the sensor's own
//! orientation). The phone tells us at commit time how far to turn them for an upright
//! picture (`CommitAck.rotation_degrees`); the pipeline rotates while decoding.

use std::fmt;

/// Clockwise rotation applied to decoded frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rotation {
    #[default]
    None,
    Clockwise90,
    Upside180,
    Clockwise270,
}

impl Rotation {
    /// Parses 0/90/180/270 (other values, also negative or > 360, are rejected).
    pub fn from_degrees(degrees: u32) -> Option<Self> {
        match degrees {
            0 | 360 => Some(Self::None),
            90 => Some(Self::Clockwise90),
            180 => Some(Self::Upside180),
            270 => Some(Self::Clockwise270),
            _ => None,
        }
    }

    pub fn degrees(self) -> u32 {
        match self {
            Self::None => 0,
            Self::Clockwise90 => 90,
            Self::Upside180 => 180,
            Self::Clockwise270 => 270,
        }
    }

    /// Whether width and height trade places (portrait output from landscape frames).
    pub fn swaps_dimensions(self) -> bool {
        matches!(self, Self::Clockwise90 | Self::Clockwise270)
    }

    /// The `video-direction` value of GStreamer's `videoflip` for this rotation, optionally
    /// followed by a left-right mirror of the rotated (upright) picture.
    ///
    /// \[**NOTE**\]: videoflip takes one direction, so rotate-then-mirror is folded into a
    /// single flip: 90° + mirror is a transpose (`ul-lr`), 270° + mirror the other diagonal
    /// (`ur-ll`), 180° + mirror a vertical flip. `tests/pipeline.rs` checks this against the
    /// two-step version.
    pub fn videoflip_direction(self, mirror: bool) -> &'static str {
        match (self, mirror) {
            (Self::None, false) => "identity",
            (Self::Clockwise90, false) => "90r",
            (Self::Upside180, false) => "180",
            (Self::Clockwise270, false) => "90l",
            (Self::None, true) => "horiz",
            (Self::Clockwise90, true) => "ul-lr",
            (Self::Upside180, true) => "vert",
            (Self::Clockwise270, true) => "ur-ll",
        }
    }
}

impl fmt::Display for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}°", self.degrees())
    }
}

/// The user's rotation setting for a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RotationChoice {
    /// Use what the phone suggests when the stream is committed.
    #[default]
    Auto,
    /// Always rotate by this much, whatever the phone says.
    Fixed(Rotation),
}

impl RotationChoice {
    /// Parses `auto` or 0/90/180/270.
    pub fn parse(text: &str) -> Option<Self> {
        if text.eq_ignore_ascii_case("auto") {
            return Some(Self::Auto);
        }
        text.parse().ok().and_then(Rotation::from_degrees).map(Self::Fixed)
    }

    /// The rotation to apply given the phone's suggestion.
    pub fn resolve(self, suggested: Rotation) -> Rotation {
        match self {
            Self::Auto => suggested,
            Self::Fixed(rotation) => rotation,
        }
    }
}

impl fmt::Display for RotationChoice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Fixed(rotation) => write!(f, "{rotation}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degrees_round_trip_and_reject_odd_angles() {
        for degrees in [0, 90, 180, 270] {
            assert_eq!(Rotation::from_degrees(degrees).unwrap().degrees(), degrees);
        }
        assert_eq!(Rotation::from_degrees(360), Some(Rotation::None));
        assert_eq!(Rotation::from_degrees(45), None);
    }

    #[test]
    fn quarter_turns_swap_dimensions() {
        assert!(Rotation::Clockwise90.swaps_dimensions());
        assert!(Rotation::Clockwise270.swaps_dimensions());
        assert!(!Rotation::Upside180.swaps_dimensions());
    }

    #[test]
    fn fixed_choice_overrides_the_phone() {
        assert_eq!(RotationChoice::parse("AUTO"), Some(RotationChoice::Auto));
        assert_eq!(RotationChoice::Auto.resolve(Rotation::Clockwise90), Rotation::Clockwise90);
        let fixed = RotationChoice::parse("180").unwrap();
        assert_eq!(fixed.resolve(Rotation::Clockwise90), Rotation::Upside180);
        assert_eq!(RotationChoice::parse("sideways"), None);
    }
}

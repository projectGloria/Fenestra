//! Profile fallback chain (spec §3.A) and encoding presets (spec §3.B).

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// Constrained Baseline 4.2 (`42e02a`): the default; the only profile Firefox accepts.
    ConstrainedBaseline,
    /// High 4.2 (`64002a`) with 0 B-frames.
    High,
    /// Main 4.2 (`4d002a`) with 0 B-frames.
    Main,
}

impl Profile {
    /// Primary -> secondary -> tertiary fallback order.
    pub const CHAIN: [Profile; 3] = [Profile::ConstrainedBaseline, Profile::High, Profile::Main];

    pub fn sdp_profile_level_id(self) -> &'static str {
        match self {
            Profile::ConstrainedBaseline => "42e02a",
            Profile::High => "64002a",
            Profile::Main => "4d002a",
        }
    }

    /// The profiles after `self` in the fallback chain.
    pub fn fallbacks(self) -> impl Iterator<Item = Profile> {
        Self::CHAIN.into_iter().skip_while(move |p| *p != self).skip(1)
    }

    /// Whether a Firefox viewer (CB / Baseline only) can decode this stream.
    pub fn firefox_compatible(self) -> bool {
        self == Profile::ConstrainedBaseline
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preset {
    pub name: &'static str,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
}

impl Preset {
    /// LAN: 1080p60 @ 6 Mbps CBR.
    pub const LAN: Preset = Preset { name: "LAN", width: 1920, height: 1080, fps: 60, bitrate: 6_000_000 };
    /// WAN: 720p60 @ 2.5 Mbps CBR.
    pub const WAN: Preset = Preset { name: "WAN", width: 1280, height: 720, fps: 60, bitrate: 2_500_000 };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_order() {
        assert_eq!(Profile::ConstrainedBaseline.fallbacks().collect::<Vec<_>>(), vec![Profile::High, Profile::Main]);
        assert_eq!(Profile::High.fallbacks().collect::<Vec<_>>(), vec![Profile::Main]);
        assert_eq!(Profile::Main.fallbacks().count(), 0);
    }

    #[test]
    fn presets_match_spec() {
        assert_eq!((Preset::LAN.width, Preset::LAN.height, Preset::LAN.fps, Preset::LAN.bitrate), (1920, 1080, 60, 6_000_000));
        assert_eq!((Preset::WAN.width, Preset::WAN.height, Preset::WAN.fps, Preset::WAN.bitrate), (1280, 720, 60, 2_500_000));
    }
}

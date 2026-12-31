//! Pure DRM connector metadata, CRTC selection, mode matching, and hotplug debounce helpers.

use crate::outputs;
use libc::dev_t;
use qtile_config::{ScreenConfig, Transform as ConfigTransform};
use qtile_core::OutputSize;
use smithay::{
    output::Mode as OutputMode,
    reexports::drm::control::{Device as ControlDevice, Mode, ModeFlags, ModeTypeFlags, connector},
    utils::Transform,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Default coalescing window for bursts of `udev` DRM hotplug events.
pub(crate) const HOTPLUG_DEBOUNCE: Duration = Duration::from_millis(100);

const EDID_HEADER: [u8; 8] = [0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00];

/// Hardware identity and physical dimensions read from a DRM connector and its EDID blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConnectorMeta {
    pub(crate) port: String,
    pub(crate) make: String,
    pub(crate) model: String,
    pub(crate) serial: Option<String>,
    pub(crate) physical_mm: (u32, u32),
}

/// Hardware-independent view of a DRM display mode for matching and unit tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ModeInfo {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) refresh_mhz: i32,
    pub(crate) preferred: bool,
}

impl ModeInfo {
    pub(crate) fn from_drm(mode: &Mode) -> Self {
        let (width, height) = mode.size();
        Self {
            width,
            height,
            refresh_mhz: mode_refresh_mhz(mode),
            preferred: mode.mode_type().contains(ModeTypeFlags::PREFERRED),
        }
    }

    pub(crate) fn output_size(self) -> Option<OutputSize> {
        OutputSize::new(i32::from(self.width), i32::from(self.height))
    }

    pub(crate) fn matches(self, size: OutputSize, refresh_mhz: i32) -> bool {
        self.output_size() == Some(size) && (self.refresh_mhz - refresh_mhz).abs() <= 1_500
    }
}

/// Format a connector name such as `eDP-1`, `DP-1`, or `HDMI-A-1`.
pub(crate) fn format_port_name(interface: connector::Interface, interface_id: u32) -> String {
    format!("{}-{interface_id}", interface.as_str())
}

/// Parse EDID 1.3/1.4 manufacturer PNP ID, monitor name (`0xFC`), and serial (`0xFF` or header).
pub(crate) fn parse_edid(bytes: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Some(block) = bytes.get(..128) else {
        return (None, None, None);
    };
    if block.get(..8) != Some(&EDID_HEADER[..])
        || block.iter().fold(0u8, |acc, &b| acc.wrapping_add(b)) != 0
    {
        return (None, None, None);
    }
    let make = match (block.get(8), block.get(9)) {
        (Some(&hi), Some(&lo)) => {
            let raw = u16::from_be_bytes([hi, lo]);
            let ch = |shift: u32| {
                let v = ((raw >> shift) & 0x1f) as u8;
                (1..=26).contains(&v).then(|| char::from(b'A' + v - 1))
            };
            ch(10)
                .zip(ch(5))
                .zip(ch(0))
                .map(|((a, b), c)| format!("{a}{b}{c}"))
        }
        _ => None,
    };
    let mut model = None;
    let mut serial = None;
    for offset in [54usize, 72, 90, 108] {
        let Some(desc) = block.get(offset..offset + 18) else {
            continue;
        };
        if desc.get(..3) != Some(&[0, 0, 0][..]) {
            continue;
        }
        let text = desc
            .get(5..18)
            .map(|raw| {
                let end = raw
                    .iter()
                    .position(|&b| matches!(b, b'\n' | b'\r' | 0))
                    .unwrap_or(raw.len());
                raw.get(..end)
                    .unwrap_or_default()
                    .iter()
                    .filter(|b| b.is_ascii_graphic() || **b == b' ')
                    .map(|&b| char::from(b))
                    .collect::<String>()
                    .trim()
                    .to_owned()
            })
            .filter(|s| !s.is_empty());
        match desc.get(3) {
            Some(0xfc) if model.is_none() => model = text,
            Some(0xff) if serial.is_none() => serial = text,
            _ => {}
        }
    }
    if serial.is_none()
        && let (Some(&b0), Some(&b1), Some(&b2), Some(&b3)) =
            (block.get(12), block.get(13), block.get(14), block.get(15))
    {
        let num = u32::from_le_bytes([b0, b1, b2, b3]);
        if num != 0 {
            serial = Some(num.to_string());
        }
    }
    (make, model, serial)
}

/// Read connector metadata from the DRM `EDID` property blob, falling back to `"Unknown"`.
pub(crate) fn read_edid_meta(
    dev: &impl ControlDevice,
    conn: connector::Handle,
    port: String,
    physical_mm: (u32, u32),
) -> ConnectorMeta {
    let mut edid = (None, None, None);
    if let Ok(props) = dev.get_properties(conn) {
        for (&prop_id, &raw_value) in props.iter() {
            if raw_value == 0 {
                continue;
            }
            if dev
                .get_property(prop_id)
                .ok()
                .and_then(|p| p.name().to_str().ok().map(str::to_owned))
                .as_deref()
                == Some("EDID")
            {
                if let Ok(blob) = dev.get_property_blob(raw_value) {
                    edid = parse_edid(&blob);
                }
                break;
            }
        }
    }
    ConnectorMeta {
        port,
        make: edid.0.unwrap_or_else(|| "Unknown".into()),
        model: edid.1.unwrap_or_else(|| "Unknown".into()),
        serial: edid.2,
        physical_mm,
    }
}

/// Reuse `current` if still valid and free; otherwise pick the first unused compatible CRTC.
pub(crate) fn select_crtc<C: Copy + PartialEq>(
    crtcs: &[C],
    used: &[C],
    encoder_crtcs: &[Vec<C>],
    current: Option<C>,
) -> Option<C> {
    let compatible = |c: C| encoder_crtcs.iter().any(|list| list.contains(&c));
    if let Some(cur) = current
        && crtcs.contains(&cur)
        && !used.contains(&cur)
        && compatible(cur)
    {
        return Some(cur);
    }
    crtcs
        .iter()
        .copied()
        .find(|&c| !used.contains(&c) && compatible(c))
}

/// Convert a DRM mode to a Smithay output mode without dividing by zero on malformed timings.
pub(crate) fn mode_refresh_mhz(mode: &Mode) -> i32 {
    let clock = u64::from(mode.clock());
    let htotal = u64::from(mode.hsync().2);
    let vtotal = u64::from(mode.vsync().2);
    if clock > 0 && htotal > 0 && vtotal > 0 {
        let mut refresh = (clock * 1_000_000 / htotal + vtotal / 2) / vtotal;
        if mode.flags().contains(ModeFlags::INTERLACE) {
            refresh = refresh.saturating_mul(2);
        }
        return i32::try_from(refresh).unwrap_or(outputs::DEFAULT_REFRESH_MHZ);
    }
    i32::try_from(u64::from(mode.vrefresh()) * 1_000)
        .ok()
        .filter(|&r| r > 0)
        .unwrap_or(outputs::DEFAULT_REFRESH_MHZ)
}

pub(crate) fn to_output_mode(mode: &Mode) -> OutputMode {
    let (w, h) = mode.size();
    OutputMode {
        size: (i32::from(w), i32::from(h)).into(),
        refresh: mode_refresh_mhz(mode),
    }
}

/// Parse `WIDTHxHEIGHT` or `WIDTHxHEIGHT@HZ` into `(width, height, optional_refresh_mhz)`.
pub(crate) fn parse_mode_spec(spec: &str) -> Option<(u16, u16, Option<i32>)> {
    let (dims, refresh) = match spec.trim().split_once('@') {
        Some((d, r)) => {
            let hz: f64 = r.trim().parse().ok()?;
            if !hz.is_finite() || hz <= 0.0 || hz > 1_000.0 {
                return None;
            }
            (d, Some((hz * 1_000.0).round() as i32))
        }
        None => (spec.trim(), None),
    };
    let (w, h) = dims.split_once('x').or_else(|| dims.split_once('X'))?;
    let width: u16 = w.trim().parse().ok()?;
    let height: u16 = h.trim().parse().ok()?;
    (width > 0 && height > 0).then_some((width, height, refresh))
}

/// Find the `[[screen]]` entry matching `port`, falling back to the first unnamed entry.
pub(crate) fn screen_config_for<'a>(
    configs: &'a [ScreenConfig],
    port: &str,
) -> Option<&'a ScreenConfig> {
    configs
        .iter()
        .find(|c| c.output.as_deref() == Some(port))
        .or_else(|| configs.iter().find(|c| c.output.is_none()))
}

/// Pick the best mode index from `modes` for `cfg`, preferring configured mode/size then preferred.
pub(crate) fn select_mode_index(modes: &[ModeInfo], cfg: Option<&ScreenConfig>) -> Option<usize> {
    if modes.is_empty() {
        return None;
    }
    if let Some(spec) = cfg
        .and_then(|c| c.mode.as_deref())
        .and_then(parse_mode_spec)
    {
        let (w, h, refresh) = spec;
        let by_spec = modes
            .iter()
            .enumerate()
            .filter(|(_, m)| m.width == w && m.height == h)
            .filter(|(_, m)| refresh.is_none_or(|r| (m.refresh_mhz - r).abs() <= 1_500))
            .min_by_key(|(_, m)| match refresh {
                Some(r) => (m.refresh_mhz - r).unsigned_abs(),
                None => u32::MAX - u32::try_from(m.refresh_mhz.max(0)).unwrap_or(0),
            })
            .map(|(i, _)| i);
        if by_spec.is_some() {
            return by_spec;
        }
    }
    if let Some((w, h)) = cfg.and_then(|c| {
        let w = u16::try_from(c.width?).ok()?;
        let h = u16::try_from(c.height?).ok()?;
        Some((w, h))
    }) {
        let by_size = modes
            .iter()
            .enumerate()
            .filter(|(_, m)| m.width == w && m.height == h)
            .max_by_key(|(_, m)| (m.preferred, m.refresh_mhz))
            .map(|(i, _)| i);
        if by_size.is_some() {
            return by_size;
        }
    }
    modes.iter().position(|m| m.preferred).or(Some(0))
}

pub(crate) fn to_smithay_transform(transform: ConfigTransform) -> Transform {
    match transform {
        ConfigTransform::Normal => Transform::Normal,
        ConfigTransform::Rotate90 => Transform::_90,
        ConfigTransform::Rotate180 => Transform::_180,
        ConfigTransform::Rotate270 => Transform::_270,
        ConfigTransform::Flipped => Transform::Flipped,
        ConfigTransform::Flipped90 => Transform::Flipped90,
        ConfigTransform::Flipped180 => Transform::Flipped180,
        ConfigTransform::Flipped270 => Transform::Flipped270,
    }
}

/// Coalesced hotplug events ready to apply after the debounce interval expires.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct HotplugBatch {
    pub(crate) removed: Vec<dev_t>,
    pub(crate) added: Vec<(dev_t, PathBuf)>,
    pub(crate) changed: Vec<dev_t>,
}

/// Debounce and coalesce bursts of `udev` added/changed/removed events per DRM device ID.
#[derive(Debug, Default)]
pub(crate) struct HotplugDebounce {
    added: BTreeMap<dev_t, PathBuf>,
    changed: BTreeSet<dev_t>,
    removed: BTreeSet<dev_t>,
    deadline: Option<Instant>,
}

impl HotplugDebounce {
    pub(crate) fn record_added(&mut self, dev_id: dev_t, path: PathBuf, now: Instant) {
        self.changed.remove(&dev_id);
        self.added.insert(dev_id, path);
        self.deadline = Some(now + HOTPLUG_DEBOUNCE);
    }

    pub(crate) fn record_changed(&mut self, dev_id: dev_t, known: bool, now: Instant) {
        if known && !self.added.contains_key(&dev_id) && !self.removed.contains(&dev_id) {
            self.changed.insert(dev_id);
            self.deadline = Some(now + HOTPLUG_DEBOUNCE);
        }
    }

    pub(crate) fn record_removed(&mut self, dev_id: dev_t, known: bool, now: Instant) {
        self.changed.remove(&dev_id);
        if self.added.remove(&dev_id).is_some() && !known {
            if self.is_empty() {
                self.deadline = None;
            }
            return;
        }
        self.removed.insert(dev_id);
        self.deadline = Some(now + HOTPLUG_DEBOUNCE);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }

    pub(crate) fn next_timeout(&self, now: Instant) -> Option<Duration> {
        self.deadline.map(|d| d.saturating_duration_since(now))
    }

    pub(crate) fn drain_ready(&mut self, now: Instant) -> Option<HotplugBatch> {
        let deadline = self.deadline?;
        if now < deadline {
            return None;
        }
        self.deadline = None;
        Some(HotplugBatch {
            removed: std::mem::take(&mut self.removed).into_iter().collect(),
            added: std::mem::take(&mut self.added).into_iter().collect(),
            changed: std::mem::take(&mut self.changed).into_iter().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg(
        output: Option<&str>,
        mode: Option<&str>,
        size: Option<(i32, i32)>,
    ) -> ScreenConfig {
        ScreenConfig {
            output: output.map(str::to_owned),
            x: None,
            y: None,
            width: size.map(|s| s.0),
            height: size.map(|s| s.1),
            mode: mode.map(str::to_owned),
            scale: None,
            transform: None,
        }
    }

    #[test]
    fn selects_crtc_reusing_current_when_compatible_and_free() {
        let crtcs = [1u32, 2, 3];
        let enc = [vec![2, 3]];
        assert_eq!(select_crtc(&crtcs, &[], &enc, Some(3)), Some(3));
        assert_eq!(select_crtc(&crtcs, &[3], &enc, Some(3)), Some(2));
        assert_eq!(select_crtc(&crtcs, &[2, 3], &enc, None), None);
    }

    #[test]
    fn matches_configured_mode_size_and_preferred_fallback() {
        let modes = [
            ModeInfo {
                width: 1280,
                height: 720,
                refresh_mhz: 60_000,
                preferred: false,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh_mhz: 60_000,
                preferred: true,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh_mhz: 144_000,
                preferred: false,
            },
        ];
        let cfgs = [
            test_cfg(Some("DP-1"), Some("1920x1080@144"), None),
            test_cfg(None, None, Some((1280, 720))),
        ];
        assert_eq!(
            select_mode_index(&modes, screen_config_for(&cfgs, "DP-1")),
            Some(2)
        );
        assert_eq!(
            select_mode_index(&modes, screen_config_for(&cfgs, "HDMI-A-1")),
            Some(0)
        );
        assert_eq!(
            select_mode_index(&modes, Some(&test_cfg(None, Some("3840x2160@60"), None))),
            Some(1)
        );
        assert_eq!(
            parse_mode_spec("1920x1080@59.94"),
            Some((1920, 1080, Some(59_940)))
        );
        assert_eq!(parse_mode_spec("0x1080"), None);
        assert_eq!(parse_mode_spec("1920x1080@0"), None);
    }

    #[test]
    fn parses_edid_base_block_and_rejects_bad_checksum() {
        let mut edid = [0u8; 128];
        edid[..8].copy_from_slice(&EDID_HEADER);
        // "SAM" -> S=19, A=1, M=13
        let pnp: u16 = (19 << 10) | (1 << 5) | 13;
        edid[8..10].copy_from_slice(&pnp.to_be_bytes());
        edid[12..16].copy_from_slice(&42u32.to_le_bytes());
        edid[54..58].copy_from_slice(&[0, 0, 0, 0xfc]);
        edid[59..68].copy_from_slice(b"Odyssey\n ");
        edid[72..76].copy_from_slice(&[0, 0, 0, 0xff]);
        edid[77..84].copy_from_slice(b"SN1234\n");
        let sum = edid[..127].iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        edid[127] = 0u8.wrapping_sub(sum);
        assert_eq!(
            parse_edid(&edid),
            (
                Some("SAM".into()),
                Some("Odyssey".into()),
                Some("SN1234".into())
            )
        );
        edid[127] = edid[127].wrapping_add(1);
        assert_eq!(parse_edid(&edid), (None, None, None));
    }

    #[test]
    fn debounces_and_coalesces_hotplug_bursts() -> Result<(), &'static str> {
        let t0 = Instant::now();
        let mut d = HotplugDebounce::default();
        // Add then remove an unknown device cancels both before the deadline fires.
        d.record_added(1, PathBuf::from("/dev/dri/card1"), t0);
        d.record_removed(1, false, t0 + Duration::from_millis(10));
        assert!(d.is_empty());
        assert_eq!(d.next_timeout(t0), None);
        // Burst of changes on a known device coalesces into one entry.
        d.record_changed(2, true, t0);
        d.record_changed(2, true, t0 + Duration::from_millis(20));
        assert_eq!(d.drain_ready(t0 + Duration::from_millis(110)), None);
        let batch = d
            .drain_ready(t0 + Duration::from_millis(120))
            .ok_or("batch should be ready")?;
        assert_eq!(
            batch,
            HotplugBatch {
                removed: vec![],
                added: vec![],
                changed: vec![2],
            }
        );
        Ok(())
    }
}

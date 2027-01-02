//! DRM gamma LUT detection, atomic/legacy application, pending-flip deferral, and restore.

use libc::dev_t;
use qtile_core::BackendError;
use smithay::{
    backend::drm::DrmDevice,
    reexports::drm::control::{
        AtomicCommitFlags, Device as ControlDevice, atomic::AtomicModeReq, crtc, property,
    },
};
use std::{
    cmp::Ordering,
    io,
    os::fd::{AsFd, AsRawFd, BorrowedFd},
};

/// Upper bound on gamma ramp length per channel (65536 entries = 384 KiB).
pub(crate) const MAX_GAMMA_SIZE: u32 = 1 << 16;

/// Stable CRTC identity key so gamma state outlives output unplugs until restore completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CrtcKey(pub(crate) dev_t, pub(crate) crtc::Handle);

impl Ord for CrtcKey {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.0, u32::from(self.1)).cmp(&(other.0, u32::from(other.1)))
    }
}

impl PartialOrd for CrtcKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[repr(C)]
struct DrmModeCreateBlob {
    data: u64,
    length: u32,
    blob_id: u32,
}

// `_IOWR('d', 0xBD, struct drm_mode_create_blob)` direction bits equal `0xC000_0000` on Linux.
const DRM_IOCTL_MODE_CREATEPROPBLOB: u32 = 0xC000_0000
    | ((std::mem::size_of::<DrmModeCreateBlob>() as u32) << 16)
    | ((b'd' as u32) << 8)
    | 0xBD;

/// Detected DRM gamma path and ramp length for one CRTC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GammaMode {
    Lut { prop: property::Handle, size: u32 },
    Legacy { size: u32 },
}

impl GammaMode {
    pub(crate) fn size(self) -> u32 {
        match self {
            Self::Lut { size, .. } | Self::Legacy { size } => size,
        }
    }
}

/// Original CRTC gamma state captured once before the first client write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SavedGamma {
    /// `None` represents `GAMMA_LUT = 0` (kernel default linear ramp).
    Blob(Option<Vec<u8>>),
    Legacy(Vec<u16>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingGamma {
    /// Apply `wanted` once `!pending_flip` and session is active.
    Set,
    /// Wait for the post-modeset frame (`queued`) to finish its VBlank before applying `wanted`.
    AfterModeCommit { queued: bool },
    /// Restore `saved` once `!pending_flip` (and after an in-flight detached flip if `wait_flip`).
    Restore { wait_flip: bool },
    /// VT switch in progress or paused; do not apply `wanted` until `on_vt_resume()`.
    Suspended,
}

/// Low-level CRTC gamma I/O seam for live DRM devices and unit-test fakes.
pub(crate) trait GammaOps {
    fn read_saved(&self, mode: GammaMode) -> Result<SavedGamma, BackendError>;
    fn write_lut(&mut self, mode: GammaMode, lut: &[u16]) -> Result<(), BackendError>;
    fn write_saved(&mut self, mode: GammaMode, saved: &SavedGamma) -> Result<(), BackendError>;
}

/// Single owner for one CRTC's gamma state (`saved`, `applied`, `wanted`, `pending`).
///
/// `saved` is captured once on the controller's first write and retained across VT switches
/// until the controller ends and hardware restore succeeds; `applied` tracks whether a custom
/// table is currently programmed on hardware.
#[derive(Debug, Clone)]
pub(crate) struct OutputGamma {
    mode: GammaMode,
    saved: Option<SavedGamma>,
    applied: bool,
    wanted: Option<Vec<u16>>,
    pending: Option<PendingGamma>,
}

impl OutputGamma {
    pub(crate) fn new(mode: GammaMode) -> Self {
        Self {
            mode,
            saved: None,
            applied: false,
            wanted: None,
            pending: None,
        }
    }

    pub(crate) fn size(&self) -> u32 {
        self.mode.size()
    }

    pub(crate) fn needs_hardware_restore(&self) -> bool {
        self.applied && self.saved.is_some()
    }

    pub(crate) fn is_idle(&self) -> bool {
        !self.applied && self.saved.is_none() && self.wanted.is_none() && self.pending.is_none()
    }

    /// Apply `lut` immediately when `can_apply` is true, or defer until flip/modeset/VT allows.
    pub(crate) fn set(
        &mut self,
        lut: &[u16],
        can_apply: bool,
        ops: &mut (impl GammaOps + ?Sized),
    ) -> Result<(), BackendError> {
        let expected = (self.mode.size() as usize).saturating_mul(3);
        if lut.len() != expected {
            return Err(BackendError::Failed("gamma LUT length mismatch".into()));
        }
        self.wanted = Some(lut.to_vec());
        if matches!(
            self.pending,
            Some(PendingGamma::Suspended | PendingGamma::AfterModeCommit { .. })
        ) {
            return Ok(());
        }
        if !can_apply {
            self.pending = Some(PendingGamma::Set);
            return Ok(());
        }
        self.apply_wanted(ops)
    }

    fn apply_wanted(&mut self, ops: &mut (impl GammaOps + ?Sized)) -> Result<(), BackendError> {
        let Some(lut) = self.wanted.clone() else {
            return Ok(());
        };
        self.pending = None;
        let captured = if self.saved.is_none() {
            match ops.read_saved(self.mode) {
                Ok(saved) => Some(saved),
                Err(err) => {
                    self.wanted = None;
                    return Err(err);
                }
            }
        } else {
            None
        };
        if let Err(err) = ops.write_lut(self.mode, &lut) {
            // If a prior LUT is currently applied on hardware, restore the saved table now.
            if self.applied {
                let _ = self.restore(true, false, ops);
            } else {
                self.wanted = None;
                self.saved = None;
            }
            return Err(err);
        }
        if let Some(saved) = captured {
            self.saved = Some(saved);
        }
        self.applied = true;
        Ok(())
    }

    /// Restore the pre-control gamma table, keeping `saved` intact until hardware restore succeeds.
    pub(crate) fn restore(
        &mut self,
        can_apply: bool,
        wait_flip: bool,
        ops: &mut (impl GammaOps + ?Sized),
    ) -> Result<(), BackendError> {
        self.wanted = None;
        let suspended = self.pending == Some(PendingGamma::Suspended);
        if !self.applied {
            self.saved = None;
            if !suspended {
                self.pending = None;
            }
            return Ok(());
        }
        if !can_apply {
            if !suspended {
                self.pending = Some(PendingGamma::Restore { wait_flip });
            }
            return Ok(());
        }
        let Some(saved) = self.saved.as_ref() else {
            self.applied = false;
            if !suspended {
                self.pending = None;
            }
            return Ok(());
        };
        match ops.write_saved(self.mode, saved) {
            Ok(()) => {
                self.applied = false;
                self.saved = None;
                if !suspended {
                    self.pending = None;
                }
                Ok(())
            }
            Err(err) => {
                if !suspended {
                    self.pending = Some(PendingGamma::Restore { wait_flip: false });
                }
                Err(err)
            }
        }
    }

    /// Defer re-applying any active LUT until a frame carrying the new mode completes VBlank.
    pub(crate) fn on_mode_changed(&mut self) {
        if self.wanted.is_some() && self.pending != Some(PendingGamma::Suspended) {
            self.pending = Some(PendingGamma::AfterModeCommit { queued: false });
        }
    }

    /// Mark that the frame committing the new mode has been queued for VBlank.
    pub(crate) fn on_mode_frame_queued(&mut self) {
        if self.pending == Some(PendingGamma::AfterModeCommit { queued: false }) {
            self.pending = Some(PendingGamma::AfterModeCommit { queued: true });
        }
    }

    /// Release `AfterModeCommit` if the post-modeset render produced no flip (`EmptyFrame`).
    pub(crate) fn on_mode_frame_empty(&mut self) {
        if self.pending == Some(PendingGamma::AfterModeCommit { queued: false }) {
            self.pending = Some(PendingGamma::Set);
        }
    }

    /// Restore hardware gamma before leaving the VT, keeping `saved` while the controller lives.
    pub(crate) fn on_vt_leave(&mut self, can_apply: bool, ops: &mut (impl GammaOps + ?Sized)) {
        self.pending = Some(PendingGamma::Suspended);
        if can_apply
            && self.applied
            && let Some(saved) = self.saved.as_ref()
            && ops.write_saved(self.mode, saved).is_ok()
        {
            self.applied = false;
        }
    }

    /// Leave VT suspension so the next safe flush re-applies `wanted` or retries `saved` restore.
    pub(crate) fn on_vt_resume(&mut self) {
        if self.pending == Some(PendingGamma::Suspended) {
            self.pending = if self.wanted.is_some() {
                Some(PendingGamma::Set)
            } else if self.applied {
                Some(PendingGamma::Restore { wait_flip: false })
            } else {
                self.saved = None;
                None
            };
        }
    }

    /// Flush ready `Set`/`Restore` work outside VBlank (skips `wait_flip`, `AfterModeCommit`, `Suspended`).
    ///
    /// Returns `false` only if an active client `Set` failed (caller should send `failed`).
    pub(crate) fn flush_ready(&mut self, ops: &mut (impl GammaOps + ?Sized)) -> bool {
        match self.pending {
            Some(PendingGamma::Set) => self.apply_wanted(ops).is_ok(),
            Some(PendingGamma::Restore { wait_flip: false }) => {
                let _ = self.restore(true, false, ops);
                true
            }
            Some(
                PendingGamma::Restore { wait_flip: true }
                | PendingGamma::AfterModeCommit { .. }
                | PendingGamma::Suspended,
            )
            | None => true,
        }
    }

    /// Flush work after a VBlank completes (releases `AfterModeCommit { queued: true }` and `wait_flip`).
    ///
    /// Returns `false` only if an active client `Set` failed (caller should send `failed`).
    pub(crate) fn flush_after_vblank(&mut self, ops: &mut (impl GammaOps + ?Sized)) -> bool {
        match self.pending {
            Some(PendingGamma::AfterModeCommit { queued: true } | PendingGamma::Set) => {
                self.apply_wanted(ops).is_ok()
            }
            Some(PendingGamma::AfterModeCommit { queued: false }) => true,
            Some(PendingGamma::Restore { .. }) => {
                let _ = self.restore(true, false, ops);
                true
            }
            Some(PendingGamma::Suspended) => {
                if self.applied
                    && let Some(saved) = self.saved.as_ref()
                    && ops.write_saved(self.mode, saved).is_ok()
                {
                    self.applied = false;
                }
                true
            }
            None => true,
        }
    }
}

/// Inspect `crtc` for `GAMMA_LUT`/`GAMMA_LUT_SIZE`, falling back to legacy `gamma_length`.
pub(crate) fn probe_mode(dev: &impl ControlDevice, crtc: crtc::Handle) -> Option<GammaMode> {
    let mut lut_prop = None;
    let mut lut_size = None;
    if let Ok(props) = dev.get_properties(crtc) {
        for (&handle, &val) in props.iter() {
            let Ok(info) = dev.get_property(handle) else {
                continue;
            };
            match info.name().to_str().ok() {
                Some("GAMMA_LUT") => lut_prop = Some(handle),
                Some("GAMMA_LUT_SIZE") => lut_size = u32::try_from(val).ok(),
                _ => {}
            }
        }
    }
    if let (Some(prop), Some(size)) = (lut_prop, lut_size)
        && (1..=MAX_GAMMA_SIZE).contains(&size)
    {
        return Some(GammaMode::Lut { prop, size });
    }
    let legacy = dev.get_crtc(crtc).ok()?.gamma_length();
    (1..=MAX_GAMMA_SIZE)
        .contains(&legacy)
        .then_some(GammaMode::Legacy { size: legacy })
}

/// Pack planar `[R..., G..., B...]` ramps into `struct drm_color_lut` bytes (`red, green, blue, 0`).
pub(crate) fn encode_lut_blob(lut: &[u16], size: u32) -> Option<Vec<u8>> {
    let n = usize::try_from(size).ok()?;
    if n == 0 || lut.len() != n.checked_mul(3)? {
        return None;
    }
    let (r, rest) = lut.split_at(n);
    let (g, b) = rest.split_at(n);
    let mut bytes = Vec::with_capacity(n.checked_mul(8)?);
    for ((&rv, &gv), &bv) in r.iter().zip(g).zip(b) {
        bytes.extend_from_slice(&rv.to_ne_bytes());
        bytes.extend_from_slice(&gv.to_ne_bytes());
        bytes.extend_from_slice(&bv.to_ne_bytes());
        bytes.extend_from_slice(&0u16.to_ne_bytes());
    }
    Some(bytes)
}

/// Build a linear identity gamma ramp of length `3 * size`.
#[cfg(test)]
pub(crate) fn identity_lut(size: u32) -> Vec<u16> {
    let n = size as usize;
    let mut ramp = Vec::with_capacity(n);
    if size == 1 {
        ramp.push(u16::MAX);
    } else if size > 1 {
        let denom = u64::from(size - 1);
        for i in 0..size {
            ramp.push(((u64::from(i) * u64::from(u16::MAX)) / denom) as u16);
        }
    }
    let mut lut = Vec::with_capacity(n * 3);
    lut.extend_from_slice(&ramp);
    lut.extend_from_slice(&ramp);
    lut.extend_from_slice(&ramp);
    lut
}

#[allow(unsafe_code)]
fn create_blob_raw(fd: BorrowedFd<'_>, bytes: &[u8]) -> io::Result<u64> {
    let length = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "gamma blob too large"))?;
    let mut req = DrmModeCreateBlob {
        data: bytes.as_ptr() as usize as u64,
        length,
        blob_id: 0,
    };
    loop {
        // SAFETY: `fd` is a valid open DRM device fd, `bytes` stays live for the ioctl, and
        // `DrmModeCreateBlob` matches Linux `struct drm_mode_create_blob` for `CREATEPROPBLOB`.
        let rc = unsafe {
            libc::ioctl(
                fd.as_raw_fd(),
                DRM_IOCTL_MODE_CREATEPROPBLOB as libc::Ioctl,
                &mut req,
            )
        };
        if rc == 0 {
            return Ok(u64::from(req.blob_id));
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn commit_gamma_blob(
    dev: &DrmDevice,
    crtc: crtc::Handle,
    prop: property::Handle,
    blob_id: u64,
) -> Result<(), BackendError> {
    if dev.is_atomic() {
        let mut req = AtomicModeReq::new();
        req.add_property(crtc, prop, property::Value::Blob(blob_id));
        dev.atomic_commit(AtomicCommitFlags::empty(), req)
            .map_err(|err| BackendError::Failed(format!("atomic GAMMA_LUT commit failed: {err}")))
    } else {
        dev.set_property(crtc, prop, blob_id)
            .map_err(|err| BackendError::Failed(format!("GAMMA_LUT set_property failed: {err}")))
    }
}

/// Live `DrmDevice` + CRTC implementation of `GammaOps`.
pub(crate) struct DrmGammaOps<'a>(pub(crate) &'a DrmDevice, pub(crate) crtc::Handle);

impl GammaOps for DrmGammaOps<'_> {
    fn read_saved(&self, mode: GammaMode) -> Result<SavedGamma, BackendError> {
        match mode {
            GammaMode::Lut { prop, .. } => {
                let props = self.0.get_properties(self.1).map_err(|err| {
                    BackendError::Failed(format!("read GAMMA_LUT properties failed: {err}"))
                })?;
                let val = props
                    .iter()
                    .find(|(h, _)| **h == prop)
                    .map(|(_, &v)| v)
                    .ok_or_else(|| BackendError::Failed("missing GAMMA_LUT property".into()))?;
                if val == 0 {
                    return Ok(SavedGamma::Blob(None));
                }
                let bytes = self.0.get_property_blob(val).map_err(|err| {
                    BackendError::Failed(format!("read GAMMA_LUT blob failed: {err}"))
                })?;
                if bytes.is_empty() {
                    return Err(BackendError::Failed("empty GAMMA_LUT blob".into()));
                }
                Ok(SavedGamma::Blob(Some(bytes)))
            }
            GammaMode::Legacy { size } => {
                let n = size as usize;
                let (mut r, mut g, mut b) = (vec![0u16; n], vec![0u16; n], vec![0u16; n]);
                self.0
                    .get_gamma(self.1, &mut r, &mut g, &mut b)
                    .map_err(|err| {
                        BackendError::Failed(format!("read legacy gamma failed: {err}"))
                    })?;
                let mut lut = Vec::with_capacity(n * 3);
                lut.extend_from_slice(&r);
                lut.extend_from_slice(&g);
                lut.extend_from_slice(&b);
                Ok(SavedGamma::Legacy(lut))
            }
        }
    }

    fn write_lut(&mut self, mode: GammaMode, lut: &[u16]) -> Result<(), BackendError> {
        match mode {
            GammaMode::Lut { prop, size } => {
                let bytes = encode_lut_blob(lut, size)
                    .ok_or_else(|| BackendError::Failed("invalid gamma LUT size".into()))?;
                let blob_id = create_blob_raw(self.0.as_fd(), &bytes).map_err(|err| {
                    BackendError::Failed(format!("create gamma blob failed: {err}"))
                })?;
                let res = commit_gamma_blob(self.0, self.1, prop, blob_id);
                let _ = self.0.destroy_property_blob(blob_id);
                res
            }
            GammaMode::Legacy { size } => {
                let n = size as usize;
                if lut.len() != n.saturating_mul(3) {
                    return Err(BackendError::Failed("invalid legacy gamma LUT size".into()));
                }
                let (r, rest) = lut.split_at(n);
                let (g, b) = rest.split_at(n);
                self.0
                    .set_gamma(self.1, r, g, b)
                    .map_err(|err| BackendError::Failed(format!("legacy set_gamma failed: {err}")))
            }
        }
    }

    fn write_saved(&mut self, mode: GammaMode, saved: &SavedGamma) -> Result<(), BackendError> {
        match (mode, saved) {
            (GammaMode::Lut { prop, .. }, SavedGamma::Blob(Some(bytes))) => {
                let blob_id = create_blob_raw(self.0.as_fd(), bytes)
                    .map_err(|err| BackendError::Failed(format!("restore blob failed: {err}")))?;
                let res = commit_gamma_blob(self.0, self.1, prop, blob_id);
                let _ = self.0.destroy_property_blob(blob_id);
                res
            }
            (GammaMode::Lut { prop, .. }, SavedGamma::Blob(None)) => {
                commit_gamma_blob(self.0, self.1, prop, 0)
            }
            (GammaMode::Legacy { size }, SavedGamma::Legacy(lut)) => {
                self.write_lut(GammaMode::Legacy { size }, lut)
            }
            _ => Err(BackendError::Failed("mismatched saved gamma state".into())),
        }
    }
}

#[cfg(test)]
pub(crate) struct TestGammaStub {
    pub(crate) pending_flip: bool,
    pub(crate) block_drain_flip: bool,
    pub(crate) fail_read_saved: bool,
    pub(crate) fail_next_write: bool,
    pub(crate) fail_next_restore: bool,
    pub(crate) current: Vec<u16>,
    pub(crate) writes: usize,
    pub(crate) restores: usize,
    pub(crate) drained_flips: usize,
}

#[cfg(test)]
impl TestGammaStub {
    pub(crate) fn new(size: u32) -> Self {
        Self {
            pending_flip: false,
            block_drain_flip: false,
            fail_read_saved: false,
            fail_next_write: false,
            fail_next_restore: false,
            current: identity_lut(size),
            writes: 0,
            restores: 0,
            drained_flips: 0,
        }
    }

    pub(crate) fn drain_flip(&mut self) {
        if self.pending_flip && !self.block_drain_flip {
            self.pending_flip = false;
            self.drained_flips += 1;
        }
    }
}

#[cfg(test)]
impl GammaOps for TestGammaStub {
    fn read_saved(&self, _mode: GammaMode) -> Result<SavedGamma, BackendError> {
        if self.fail_read_saved {
            return Err(BackendError::Failed("injected DRM gamma read error".into()));
        }
        Ok(SavedGamma::Legacy(self.current.clone()))
    }

    fn write_lut(&mut self, _mode: GammaMode, lut: &[u16]) -> Result<(), BackendError> {
        if self.fail_next_write {
            self.fail_next_write = false;
            return Err(BackendError::Failed("injected DRM gamma error".into()));
        }
        self.current = lut.to_vec();
        self.writes += 1;
        Ok(())
    }

    fn write_saved(&mut self, _mode: GammaMode, saved: &SavedGamma) -> Result<(), BackendError> {
        if self.fail_next_restore {
            self.fail_next_restore = false;
            return Err(BackendError::Failed(
                "injected DRM gamma restore error".into(),
            ));
        }
        if let SavedGamma::Legacy(lut) = saved {
            self.current = lut.clone();
        }
        self.restores += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_drm_color_lut_and_linear_identity() -> Result<(), &'static str> {
        let lut = [1u16, 2, 10, 20, 100, 200];
        let bytes = encode_lut_blob(&lut, 2).ok_or("expected encoded blob")?;
        assert_eq!(bytes.len(), 16);
        let mut expected = Vec::new();
        for entry in [[1u16, 10, 100, 0], [2, 20, 200, 0]] {
            for v in entry {
                expected.extend_from_slice(&v.to_ne_bytes());
            }
        }
        assert_eq!(bytes, expected);
        assert_eq!(encode_lut_blob(&lut, 3), None);
        assert_eq!(encode_lut_blob(&[], 0), None);

        let id = identity_lut(4);
        assert_eq!(
            id,
            vec![
                0, 21845, 43690, 65535, 0, 21845, 43690, 65535, 0, 21845, 43690, 65535
            ]
        );
        assert_eq!(identity_lut(1), vec![u16::MAX, u16::MAX, u16::MAX]);
        Ok(())
    }

    #[test]
    fn snapshot_failure_refuses_first_write_and_restore_error_preserves_saved()
    -> Result<(), BackendError> {
        let mode = GammaMode::Legacy { size: 4 };
        let mut gamma = OutputGamma::new(mode);
        let mut hw = TestGammaStub::new(4);
        let custom_orig = vec![7u16; 12];
        hw.current = custom_orig.clone();
        let warm = vec![10u16; 12];

        hw.fail_read_saved = true;
        assert!(gamma.set(&warm, true, &mut hw).is_err());
        assert_eq!(hw.current, custom_orig);
        assert_eq!(hw.writes, 0);
        assert!(!gamma.needs_hardware_restore());

        hw.fail_read_saved = false;
        gamma.set(&warm, true, &mut hw)?;
        assert_eq!(hw.current, warm);
        hw.fail_next_restore = true;
        assert!(gamma.restore(true, false, &mut hw).is_err());
        assert!(gamma.needs_hardware_restore());
        assert_eq!(hw.current, warm);
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, custom_orig);
        assert!(gamma.is_idle());
        Ok(())
    }

    #[test]
    fn failed_later_write_restores_saved_and_modeset_waits_for_new_mode_vblank()
    -> Result<(), BackendError> {
        let mode = GammaMode::Legacy { size: 4 };
        let mut gamma = OutputGamma::new(mode);
        let mut hw = TestGammaStub::new(4);
        let orig = hw.current.clone();
        let warm = vec![10u16; 12];
        let warm2 = vec![20u16; 12];

        gamma.set(&warm, false, &mut hw)?;
        assert_eq!(hw.current, orig);
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, warm);

        // Mode change waits for the NEW mode's frame; an old in-flight VBlank must not release it.
        gamma.on_mode_changed();
        hw.current = orig.clone();
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, orig);
        assert!(gamma.flush_after_vblank(&mut hw));
        assert_eq!(
            hw.current, orig,
            "old in-flight vblank must not release AfterModeCommit"
        );
        gamma.on_mode_frame_queued();
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, orig);
        assert!(gamma.flush_after_vblank(&mut hw));
        assert_eq!(hw.current, warm);

        // Failed later write restores the saved table so the screen is not left tinted.
        hw.fail_next_write = true;
        assert!(gamma.set(&warm2, true, &mut hw).is_err());
        assert_eq!(hw.current, orig);
        assert!(gamma.is_idle());
        Ok(())
    }

    #[test]
    fn vt_leave_preserves_original_saved_table_across_other_vt_changes() -> Result<(), BackendError>
    {
        let mode = GammaMode::Legacy { size: 4 };
        let mut gamma = OutputGamma::new(mode);
        let mut hw = TestGammaStub::new(4);
        let custom_orig = vec![7u16; 12];
        let vt2_other = vec![99u16; 12];
        let warm = vec![10u16; 12];
        hw.current = custom_orig.clone();

        gamma.set(&warm, true, &mut hw)?;
        gamma.on_vt_leave(true, &mut hw);
        assert_eq!(hw.current, custom_orig);
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, custom_orig);

        // Another VT changes hardware gamma before activation; resume must NOT overwrite `saved`.
        hw.current = vt2_other;
        gamma.on_vt_resume();
        assert!(gamma.flush_ready(&mut hw));
        assert_eq!(hw.current, warm);

        // Controller destroy restores the true pre-control `custom_orig`.
        gamma.restore(true, false, &mut hw)?;
        assert_eq!(hw.current, custom_orig);
        assert!(gamma.is_idle());
        Ok(())
    }
}

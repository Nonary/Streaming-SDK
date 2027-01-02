// Only Win32 buffers with initialized fields cross this boundary.
#![allow(unsafe_code)]

use std::mem::size_of;
use windows::Win32::{
    Devices::Display::*,
    Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID, POINTL},
    Graphics::Gdi::{DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE},
};

use super::{Failure, Mode, Published, driver::interface_instance};
use crate::windows::DesktopOutput;

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub(super) adapter: LUID,
    pub(super) id: u32,
    pub(super) connector: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Binding {
    pub source: LUID,
    pub source_id: u32,
    pub adapter: LUID,
    pub id: u32,
    pub rotation: u32,
}

impl Binding {
    pub(super) fn same_path(self, other: Self) -> bool {
        Self {
            rotation: other.rotation,
            ..self
        } == other
    }

    pub(super) fn active_hdr(self) -> bool {
        crate::windows::native::remote_color(self.adapter, self.id)
            .is_some_and(|(_, active)| active)
    }
}

impl Target {
    fn matches(self, path: &DISPLAYCONFIG_PATH_INFO) -> bool {
        path.targetInfo.adapterId == self.adapter && path.targetInfo.id == self.id
    }
}

#[derive(Clone)]
pub(super) struct Topology {
    paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

impl Topology {
    pub(super) fn active() -> Result<Self, Failure> {
        query(QDC_ONLY_ACTIVE_PATHS)
    }

    pub(super) fn has_target(&self, target: Target) -> bool {
        self.paths.iter().any(|path| target.matches(path))
    }

    /// Apply Windows per-monitor DPI scaling (CCD -3 / -4, mirroring Vibepollo)
    /// to the active Sunshine virtual display source path, clamped to the
    /// supported [min_scale_rel..=max_scale_rel] range reported by Windows.
    pub(super) fn apply_dpi_scale(
        &self,
        target: Target,
        target_percent: u32,
    ) -> Result<(u32, u32), i32> {
        let path = self
            .paths
            .iter()
            .find(|path| target.matches(path))
            .ok_or(1168)?; // ERROR_NOT_FOUND
        let mut get = DpiScaleGet {
            header: header(
                DISPLAYCONFIG_DEVICE_INFO_TYPE(-3),
                path.sourceInfo.adapterId,
                path.sourceInfo.id,
                size_of::<DpiScaleGet>(),
            ),
            min_scale_rel: 0,
            cur_scale_rel: 0,
            max_scale_rel: 0,
        };
        // SAFETY: header describes the allocated 32-byte GET_DPI_SCALE buffer.
        let get_rc = unsafe { DisplayConfigGetDeviceInfo(&raw mut get.header) };
        if get_rc != 0 {
            return Err(get_rc);
        }
        let Some((desired_rel, applied_pct, rec_pct)) =
            compute_dpi_scale(target_percent, get.min_scale_rel, get.max_scale_rel)
        else {
            return Err(13); // ERROR_INVALID_DATA
        };
        if get.cur_scale_rel == desired_rel {
            return Ok((applied_pct, rec_pct));
        }
        let set = DpiScaleSet {
            header: header(
                DISPLAYCONFIG_DEVICE_INFO_TYPE(-4),
                path.sourceInfo.adapterId,
                path.sourceInfo.id,
                size_of::<DpiScaleSet>(),
            ),
            scale_rel: desired_rel,
        };
        // SAFETY: header describes the initialized 24-byte SET_DPI_SCALE buffer.
        let set_rc = unsafe { DisplayConfigSetDeviceInfo(&raw const set.header) };
        if set_rc != 0 {
            return Err(set_rc);
        }
        Ok((applied_pct, rec_pct))
    }

    pub(super) fn output(&self, target: Target) -> Result<Option<(Published, u16)>, Failure> {
        let mut paths = self.paths.iter().filter(|path| target.matches(path));
        let Some(path) = paths.next() else {
            return Ok(None);
        };
        if paths.next().is_some() {
            return Err(Failure::Source);
        }
        let Some(name) = target_name(path) else {
            return Ok(None);
        };
        if !sunshine_output(name.outputTechnology) {
            return Err(Failure::Source);
        }
        // CCD assigns its own connector instance number. Use the driver
        // connector index only against the driver's inventory response.
        let Some(product) = edid_product(&name) else {
            return Ok(None);
        };
        Ok(self.publish(path, &name).map(|output| (output, product)))
    }

    /// A RemoteDisplayEnum device presents exactly one sign-in path. Some
    /// versions report OTHER, so require the actual adapter devnode and EDID
    /// instead of loosening the console monitor technology check.
    pub(super) fn remote(
        &self,
        instance: &str,
        product: u16,
    ) -> Result<(Published, Binding), Failure> {
        let [path] = self.paths.as_slice() else {
            return Err(Failure::Source);
        };
        if adapter_instance(path.targetInfo.adapterId).as_deref() != Some(instance) {
            return Err(Failure::Source);
        }
        let name = target_name(path).ok_or(Failure::Source)?;
        if edid_product(&name) != Some(product) {
            return Err(Failure::Source);
        }
        let output = self.publish(path, &name).ok_or(Failure::Source)?;
        Ok((
            output,
            Binding {
                source: path.sourceInfo.adapterId,
                source_id: path.sourceInfo.id,
                adapter: path.targetInfo.adapterId,
                id: path.targetInfo.id,
                rotation: path.targetInfo.rotation.0 as u32,
            },
        ))
    }

    pub(super) fn borrowed(
        &self,
        monitor_interface: &str,
        instance: &str,
    ) -> Result<(Published, u16), Failure> {
        let mut matches = self.paths.iter().filter_map(|path| {
            let name = target_name(path)?;
            let interface = read_string(&name.monitorDevicePath)?;
            (interface.eq_ignore_ascii_case(monitor_interface)
                && sunshine_output(name.outputTechnology))
            .then_some((path, name))
        });
        let (path, name) = matches.next().ok_or(Failure::Source)?;
        if matches.next().is_some()
            || adapter_instance(path.targetInfo.adapterId).as_deref() != Some(instance)
        {
            return Err(Failure::Source);
        }
        let output = self.publish(path, &name).ok_or(Failure::Source)?;
        Ok((output, edid_product(&name).ok_or(Failure::Source)?))
    }

    fn publish(
        &self,
        path: &DISPLAYCONFIG_PATH_INFO,
        target: &DISPLAYCONFIG_TARGET_DEVICE_NAME,
    ) -> Option<Published> {
        if !path.targetInfo.targetAvailable.as_bool()
            || self
                .paths
                .iter()
                .filter(|peer| same_source(path, peer))
                .count()
                != 1
        {
            return None;
        }
        let source = path.sourceInfo;
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: header(
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                source.adapterId,
                source.id,
                size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(),
            ),
            ..Default::default()
        };
        // SAFETY: The header describes the allocated writable source-name buffer.
        if unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) } != 0 {
            return None;
        }
        let device_name = read_string(&name.viewGdiDeviceName)?.to_ascii_uppercase();
        let suffix = device_name.strip_prefix(r"\\.\DISPLAY")?;
        if suffix.is_empty() || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let monitor_interface = read_string(&target.monitorDevicePath)?.to_ascii_uppercase();
        if !monitor_interface.starts_with(r"\\?\DISPLAY#") {
            return None;
        }
        let source_mode = self.source_mode(path)?;
        if source_mode.width == 0 || source_mode.height == 0 {
            return None;
        }
        let refresh_millihz = millihertz(path.targetInfo.refreshRate)?;
        Some(Published {
            desktop: DesktopOutput {
                device_name,
                mode: Mode {
                    width: source_mode.width,
                    height: source_mode.height,
                    refresh_millihz,
                },
                left: source_mode.position.x,
                top: source_mode.position.y,
            },
            monitor_interface,
        })
    }

    pub(super) fn preserves(&self, baseline: &Self, target: Target) -> bool {
        self.matches_peers(baseline, |path| !target.matches(path))
    }

    pub(super) fn same_peers(&self, baseline: &Self) -> bool {
        self.matches_peers(baseline, |_| true)
    }

    #[cfg(test)]
    pub(super) fn sole_primary(&self) -> bool {
        matches!(self.paths.as_slice(), [path] if self.source_mode(path).is_some_and(|s| s.position == POINTL::default()))
    }

    #[cfg(test)]
    pub(super) fn contains_interface(&self, interface: &str) -> bool {
        self.paths.iter().filter_map(target_name).any(|name| {
            read_string(&name.monitorDevicePath)
                .is_some_and(|path| path.eq_ignore_ascii_case(interface))
        })
    }

    fn matches_peers(
        &self,
        baseline: &Self,
        keep: impl Fn(&DISPLAYCONFIG_PATH_INFO) -> bool,
    ) -> bool {
        if self.paths.iter().filter(|path| keep(path)).count() != baseline.paths.len() {
            return false;
        }
        baseline.paths.iter().all(|original| {
            self.paths.iter().any(|current| {
                keep(current)
                    && same_source(current, original)
                    && current.targetInfo.adapterId == original.targetInfo.adapterId
                    && current.targetInfo.id == original.targetInfo.id
                    && current.targetInfo.refreshRate == original.targetInfo.refreshRate
                    && current.targetInfo.rotation == original.targetInfo.rotation
                    && current.targetInfo.scaling == original.targetInfo.scaling
                    && current.targetInfo.scanLineOrdering == original.targetInfo.scanLineOrdering
                    && self
                        .source_mode(current)
                        .is_some_and(|mode| Some(mode) == baseline.source_mode(original))
            })
        })
    }

    /// Windows can make the newly arrived target primary and translate the
    /// entire desktop. Undo only that uniform translation, using the live
    /// paths. Any other change to a peer still invalidates this operation.
    pub(super) fn restore_origin(&self, baseline: &Self, target: Target) -> Option<Self> {
        let owned = self.paths.iter().find(|p| target.matches(p))?;
        let position = self.source_mode(owned)?.position;
        if (position.x, position.y) != (0, 0)
            || self.paths.iter().filter(|p| same_source(owned, p)).count() != 1
            || self.paths.iter().filter(|p| target.matches(p)).count() != 1
        {
            return None;
        }
        let primary = baseline.paths.iter().find(|p| {
            baseline
                .source_mode(p)
                .is_some_and(|m| (m.position.x, m.position.y) == (0, 0))
        })?;
        let shifted = self.paths.iter().find(|p| same_source(primary, p))?;
        let offset = self.source_mode(shifted)?.position;
        if (offset.x, offset.y) == (0, 0) {
            return None;
        }
        let mut next = self.clone();
        for path in &self.paths {
            let mut source = self.source_mode(path)?;
            source.position.x = source.position.x.checked_sub(offset.x)?;
            source.position.y = source.position.y.checked_sub(offset.y)?;
            next.modes.get_mut(Self::source_index(path))?.Anonymous =
                DISPLAYCONFIG_MODE_INFO_0 { sourceMode: source };
        }
        next.preserves(baseline, target).then_some(next)
    }

    pub(super) fn prepare_target(
        current: &Self,
        target: Target,
        mode: Mode,
    ) -> Result<Option<Self>, Failure> {
        let all = query(QDC_ALL_PATHS)?;
        let Some(mut selected) = all.paths.iter().copied().find(|path| {
            target.matches(path)
                && path.targetInfo.targetAvailable.as_bool()
                && sunshine_output(path.targetInfo.outputTechnology)
                && current
                    .paths
                    .iter()
                    .all(|peer| target.matches(peer) || !same_source(path, peer))
        }) else {
            return Ok(None);
        };
        let position =
            if let Some(existing) = current.paths.iter().find(|path| target.matches(path)) {
                current
                    .source_mode(existing)
                    .ok_or(Failure::Topology)?
                    .position
            } else {
                let mut next_origin = (0i64, 0);
                for path in &current.paths {
                    let existing = current.source_mode(path).ok_or(Failure::Topology)?;
                    let right_edge = i64::from(existing.position.x) + i64::from(existing.width);
                    if right_edge > next_origin.0 {
                        next_origin = (right_edge, existing.position.y);
                    }
                }
                POINTL {
                    x: i32::try_from(next_origin.0).map_err(|_| Failure::Topology)?,
                    y: next_origin.1,
                }
            };

        // Keep every peer path and all of its indexed modes. Only rebind
        // the new target and its private source to the appended source mode.
        let mut paths: Vec<_> = current
            .paths
            .iter()
            .copied()
            .filter(|path| !target.matches(path))
            .collect();
        let mut modes = current.modes.clone();
        let source = DISPLAYCONFIG_SOURCE_MODE {
            width: mode.width,
            height: mode.height,
            pixelFormat: DISPLAYCONFIG_PIXELFORMAT_32BPP,
            position,
        };
        let source_mode = DISPLAYCONFIG_MODE_INFO {
            infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
            id: selected.sourceInfo.id,
            adapterId: selected.sourceInfo.adapterId,
            Anonymous: DISPLAYCONFIG_MODE_INFO_0 { sourceMode: source },
        };
        let mode_index = insert_mode(&mut modes, source_mode);
        selected.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        selected.targetInfo.refreshRate = DISPLAYCONFIG_RATIONAL {
            Numerator: mode.refresh_millihz,
            Denominator: 1000,
        };
        selected.targetInfo.scanLineOrdering = DISPLAYCONFIG_SCANLINE_ORDERING_PROGRESSIVE;
        selected.targetInfo.Anonymous = DISPLAYCONFIG_PATH_TARGET_INFO_0 {
            modeInfoIdx: u32::MAX,
        };
        // Bind the driver's advertised preferred timing when it matches the
        // stream dimensions. Strict validation then keeps all supplied peer
        // modes and positions fixed.
        if let Some(preferred) = preferred_mode(target, mode) {
            selected.targetInfo.refreshRate = preferred.targetMode.targetVideoSignalInfo.vSyncFreq;
            let target_index = insert_mode(
                &mut modes,
                DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET,
                    id: selected.targetInfo.id,
                    adapterId: selected.targetInfo.adapterId,
                    Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                        targetMode: preferred.targetMode,
                    },
                },
            );
            selected.targetInfo.Anonymous = DISPLAYCONFIG_PATH_TARGET_INFO_0 {
                modeInfoIdx: if virtual_indices(&selected) {
                    (target_index << 16) | 0xffff
                } else {
                    target_index
                },
            };
        }
        selected.sourceInfo.Anonymous = DISPLAYCONFIG_PATH_SOURCE_INFO_0 {
            // sourceModeInfoIdx occupies the high 16 bits. An invalid clone
            // group keeps the newly selected source in extended mode.
            modeInfoIdx: if virtual_indices(&selected) {
                (mode_index << 16) | 0xffff
            } else {
                mode_index
            },
        };
        paths.push(selected);
        Ok(Some(Self { paths, modes }))
    }

    /// Keep the driver's original source/target mode indices, including virtual
    /// mode indices. Unreferenced modes are ignored by CCD. Never split a clone.
    pub(super) fn exclusive(&self, target: Target) -> Option<Self> {
        let path = self.paths.iter().find(|p| target.matches(p))?;
        if self
            .paths
            .iter()
            .filter(|p| same_source(path, p) || target.matches(p))
            .count()
            != 1
        {
            return None;
        }
        let mut source = self.source_mode(path)?;
        source.position = POINTL::default();
        let mut modes = self.modes.clone();
        modes.get_mut(Self::source_index(path))?.Anonymous =
            DISPLAYCONFIG_MODE_INFO_0 { sourceMode: source };
        Some(Self {
            paths: vec![*path],
            modes,
        })
    }

    pub(super) fn only(&self, target: Target) -> bool {
        matches!(self.paths.as_slice(), [path] if target.matches(path))
    }

    pub(super) fn apply(&self) -> Result<(), Failure> {
        let flags = SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE;
        // SAFETY: Both slices have the declared Win32 structures. This is a
        // temporary topology; no persistence/topology-wide reset.
        for action in [SDC_VALIDATE, SDC_APPLY] {
            let status =
                unsafe { SetDisplayConfig(Some(&self.paths), Some(&self.modes), flags | action) };
            if status != 0 {
                return Err(Failure::Apply(status));
            }
        }
        Ok(())
    }

    /// Apollo uses the lowest bottom corner among monitors tied for
    /// rightmost edge. Moving only the leased source preserves the primary.
    pub(super) fn corner_layout(&self, target: Target) -> Option<(Self, POINTL)> {
        let path = self.paths.iter().find(|path| target.matches(path))?;
        let mut source = self.source_mode(path)?;
        let mut corner = None;
        for peer in self.paths.iter().filter(|p| !std::ptr::eq(*p, path)) {
            if same_source(peer, path) || target.matches(peer) {
                return None;
            }
            let mode = self.source_mode(peer)?;
            let right = i64::from(mode.position.x) + i64::from(mode.width);
            let bottom = i64::from(mode.position.y) + i64::from(mode.height);
            corner = corner.max(Some((right, bottom)));
        }
        let mut next = self.clone();
        if let Some((x, y)) = corner {
            // Moving the primary would require changing all peer coordinates.
            if source.position.x == 0 && source.position.y == 0 {
                return None;
            }
            source.position = POINTL {
                x: x.try_into().ok()?,
                y: y.try_into().ok()?,
            };
            next.modes.get_mut(Self::source_index(path))?.Anonymous =
                DISPLAYCONFIG_MODE_INFO_0 { sourceMode: source };
        }
        Some((next, source.position))
    }

    fn source_index(path: &DISPLAYCONFIG_PATH_INFO) -> usize {
        // SAFETY: Both overlay members read the same initialized u32 word.
        let mode_index = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        let mode_index = if virtual_indices(path) {
            mode_index >> 16
        } else {
            mode_index
        };
        mode_index as usize
    }

    fn source_mode(&self, path: &DISPLAYCONFIG_PATH_INFO) -> Option<DISPLAYCONFIG_SOURCE_MODE> {
        let mode = self.modes.get(Self::source_index(path))?;
        if mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            || mode.adapterId != path.sourceInfo.adapterId
            || mode.id != path.sourceInfo.id
        {
            return None;
        }
        // SAFETY: The mode tag selects the sourceMode variant.
        Some(unsafe { mode.Anonymous.sourceMode })
    }
}

fn insert_mode(modes: &mut Vec<DISPLAYCONFIG_MODE_INFO>, mode: DISPLAYCONFIG_MODE_INFO) -> u32 {
    if let Some(index) = modes.iter().position(|existing| {
        existing.infoType == mode.infoType
            && existing.id == mode.id
            && existing.adapterId == mode.adapterId
    }) {
        modes[index] = mode;
        return index as u32;
    }
    let index = modes.len() as u32;
    modes.push(mode);
    index
}

fn preferred_mode(target: Target, mode: Mode) -> Option<DISPLAYCONFIG_TARGET_PREFERRED_MODE> {
    let mut preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
            target.adapter,
            target.id,
            size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>(),
        ),
        ..Default::default()
    };
    // SAFETY: The header describes the complete writable preferred mode buffer.
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut preferred.header) } != 0
        || (preferred.width, preferred.height) != (mode.width, mode.height)
        || millihertz(preferred.targetMode.targetVideoSignalInfo.vSyncFreq).is_none()
    {
        return None;
    }
    Some(preferred)
}

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<Topology, Failure> {
    let flags = flags | QDC_VIRTUAL_MODE_AWARE;
    for _ in 0..4 {
        let mut path_count = 0;
        let mut mode_count = 0;
        // SAFETY: The output pointers refer to initialized counters.
        if unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) }
            != ERROR_SUCCESS
            || path_count > 4096
            || mode_count > 8192
        {
            return Err(Failure::Topology);
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: Each initialized buffer covers the supplied capacity, and
        // neither supported query flag needs a topology ID output pointer.
        match unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        } {
            ERROR_SUCCESS => {
                paths.truncate(path_count as usize);
                modes.truncate(mode_count as usize);
                return Ok(Topology { paths, modes });
            }
            ERROR_INSUFFICIENT_BUFFER => {}
            _ => return Err(Failure::Topology),
        }
    }
    Err(Failure::Topology)
}

pub(super) fn adapter_instance(adapter: LUID) -> Option<String> {
    let mut name = DISPLAYCONFIG_ADAPTER_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME,
            adapter,
            0,
            size_of::<DISPLAYCONFIG_ADAPTER_NAME>(),
        ),
        ..Default::default()
    };
    // SAFETY: The initialized header describes the writable adapter-name buffer.
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) } != 0 {
        return None;
    }
    let end = name.adapterDevicePath.iter().position(|&unit| unit == 0)?;
    interface_instance(&name.adapterDevicePath[..=end])
}

fn target_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<DISPLAYCONFIG_TARGET_DEVICE_NAME> {
    let mut name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: header(
            DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            path.targetInfo.adapterId,
            path.targetInfo.id,
            size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>(),
        ),
        ..Default::default()
    };
    // SAFETY: The initialized header describes the writable target-name buffer.
    (unsafe { DisplayConfigGetDeviceInfo(&raw mut name.header) } == 0).then_some(name)
}

fn header(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter: LUID,
    id: u32,
    size: usize,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size as u32,
        adapterId: adapter,
        id,
    }
}

// Sunshine also publishes a DisplayPort sink for high-refresh HDR. This
// check only filters sink types; both owned and borrowed paths separately
// require the adapter PnP instance of the opened control device.
fn sunshine_output(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    matches!(
        technology,
        DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
            | DISPLAYCONFIG_OUTPUT_TECHNOLOGY_DISPLAYPORT_EXTERNAL
    )
}

fn edid_product(target: &DISPLAYCONFIG_TARGET_DEVICE_NAME) -> Option<u16> {
    // SAFETY: The scalar union word holds DISPLAYCONFIG_TARGET_DEVICE_NAME_FLAGS.
    let flags = unsafe { target.flags.Anonymous.value };
    (flags & (1 << 2) != 0).then_some(target.edidProductCodeId)
}

fn virtual_indices(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE != 0
}

fn same_source(a: &DISPLAYCONFIG_PATH_INFO, b: &DISPLAYCONFIG_PATH_INFO) -> bool {
    a.sourceInfo.adapterId == b.sourceInfo.adapterId && a.sourceInfo.id == b.sourceInfo.id
}

fn millihertz(rational: DISPLAYCONFIG_RATIONAL) -> Option<u32> {
    let divisor = u64::from(rational.Denominator);
    if rational.Numerator == 0 || divisor == 0 {
        return None;
    }
    u32::try_from((u64::from(rational.Numerator) * 1000 + divisor / 2) / divisor).ok()
}

fn read_string(buffer: &[u16]) -> Option<String> {
    let end = buffer.iter().position(|&unit| unit == 0)?;
    String::from_utf16(&buffer[..end]).ok()
}

const DPI_SCALE_TABLE: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

#[repr(C)]
struct DpiScaleGet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    min_scale_rel: i32,
    cur_scale_rel: i32,
    max_scale_rel: i32,
}

#[repr(C)]
struct DpiScaleSet {
    header: DISPLAYCONFIG_DEVICE_INFO_HEADER,
    scale_rel: i32,
}

fn compute_dpi_scale(target_percent: u32, min_rel: i32, max_rel: i32) -> Option<(i32, u32, u32)> {
    if min_rel > max_rel {
        return None;
    }
    let rec_idx = i32::try_from(-i64::from(min_rel)).ok()?;
    let rec_pct = *DPI_SCALE_TABLE.get(usize::try_from(rec_idx).ok()?)?;
    let target_idx = DPI_SCALE_TABLE
        .iter()
        .enumerate()
        .min_by_key(|(_, pct)| target_percent.abs_diff(**pct))?
        .0 as i32;
    let desired_rel = (target_idx - rec_idx).clamp(min_rel, max_rel);
    let applied_idx = usize::try_from(rec_idx + desired_rel).ok()?;
    let applied_pct = *DPI_SCALE_TABLE.get(applied_idx)?;
    Some((desired_rel, applied_pct, rec_pct))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(origins: &[(i32, i32)]) -> (Topology, Target) {
        let mut layout = Topology {
            paths: vec![],
            modes: vec![],
        };
        for (index, &(x, y)) in origins.iter().enumerate() {
            let id = index as u32;
            let mut path = DISPLAYCONFIG_PATH_INFO::default();
            path.sourceInfo.id = id;
            path.targetInfo.id = id;
            path.flags = DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE;
            path.sourceInfo.Anonymous = DISPLAYCONFIG_PATH_SOURCE_INFO_0 {
                modeInfoIdx: (id << 16) | 0xffff,
            };
            layout.paths.push(path);
            layout.modes.push(DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                id,
                Anonymous: DISPLAYCONFIG_MODE_INFO_0 {
                    sourceMode: DISPLAYCONFIG_SOURCE_MODE {
                        width: 1920,
                        height: 1080,
                        position: POINTL { x, y },
                        ..Default::default()
                    },
                },
                ..Default::default()
            });
        }
        (
            layout,
            Target {
                adapter: LUID::default(),
                id: 0,
                connector: 0,
            },
        )
    }

    #[test]
    fn exclusive_keeps_the_selected_timing_and_refuses_ambiguous_or_missing_paths() {
        let (mut before, target) = fixture(&[(1920, 120), (0, 0), (-1920, 0)]);
        let next = before.exclusive(target).unwrap();
        assert!(next.only(target));
        assert_eq!(
            next.source_mode(&next.paths[0]).unwrap().position,
            POINTL::default()
        );
        assert_eq!(
            before.source_mode(&before.paths[0]).unwrap().position.x,
            1920
        );
        assert!(before.exclusive(Target { id: 10, ..target }).is_none());
        before.paths[1].sourceInfo = before.paths[0].sourceInfo;
        assert!(before.exclusive(target).is_none());
    }

    #[test]
    fn arrival_can_only_undo_a_uniform_primary_shift() {
        let (current, target) = fixture(&[(0, 0), (1280, 0), (3200, 0)]);
        let (mut baseline, _) = fixture(&[(-1280, 0), (0, 0), (1920, 0)]);
        baseline.paths.remove(0);
        let repaired = current.restore_origin(&baseline, target).unwrap();
        assert!(repaired.preserves(&baseline, target));
        assert_eq!(
            repaired.source_mode(&repaired.paths[0]).unwrap().position.x,
            -1280
        );
        assert!(repaired.restore_origin(&baseline, target).is_none());
        let (drift, _) = fixture(&[(0, 0), (1280, 0), (3200, 1)]);
        assert!(drift.restore_origin(&baseline, target).is_none());
        let mut changed = current.clone();
        changed.paths[1].targetInfo.refreshRate.Numerator = 120;
        assert!(changed.restore_origin(&baseline, target).is_none());
        let mut clone = current.clone();
        clone.paths[1].sourceInfo = clone.paths[0].sourceInfo;
        assert!(clone.restore_origin(&baseline, target).is_none());
    }

    #[test]
    fn owned_corner_keeps_every_peer_and_rejects_clones_primary_and_overflow() {
        let (before, target) = fixture(&[(-1920, 0), (0, 0), (1920, -1080), (1920, 0), (0, 1080)]);
        let (layout, corner) = before.corner_layout(target).unwrap();
        assert_eq!((corner.x, corner.y), (3840, 1080));
        for (i, path) in layout.paths.iter().enumerate() {
            let after = layout.source_mode(path).unwrap();
            if i == 0 {
                assert_eq!(after.position, corner);
            } else {
                assert_eq!(after, before.source_mode(path).unwrap());
            }
        }
        assert!(layout.same_peers(&layout.corner_layout(target).unwrap().0));
        let (mut clone, target) = fixture(&[(1920, 0), (0, 0)]);
        clone.paths[1].sourceInfo = clone.paths[0].sourceInfo;
        assert!(clone.corner_layout(target).is_none());
        assert!(
            fixture(&[(0, 0), (1920, 0)])
                .0
                .corner_layout(target)
                .is_none()
        );
        assert!(
            fixture(&[(1, 0), (i32::MAX, 0)])
                .0
                .corner_layout(target)
                .is_none()
        );
        let (alone, target) = fixture(&[(0, 0)]);
        assert!(alone.same_peers(&alone.corner_layout(target).unwrap().0));
    }

    #[test]
    fn dpi_scale_clamps_to_windows_reported_bounds() {
        assert_eq!(size_of::<DpiScaleGet>(), 32);
        assert_eq!(size_of::<DpiScaleSet>(), 24);
        // 2532x1170 caps at max_rel=3 (175%, recommended 100%).
        assert_eq!(compute_dpi_scale(200, 0, 3), Some((3, 175, 100)));
        // 2752x2064 allows 200% (max_rel=4, recommended 100%).
        assert_eq!(compute_dpi_scale(200, 0, 4), Some((4, 200, 100)));
        // Display recommending 150% (min_rel=-2) targeting 200% -> rel=+2.
        assert_eq!(compute_dpi_scale(200, -2, 4), Some((2, 200, 150)));
        // Invalid inverted bounds are rejected.
        assert_eq!(compute_dpi_scale(200, 3, 1), None);
    }
}

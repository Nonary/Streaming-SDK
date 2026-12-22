//! Atomic KMS plane verification for the selected full-output scanout.
#![allow(unsafe_code)]

use super::{invalid_data, source_context};
use rustix::ioctl::{Updater, ioctl, opcode};
use std::io;
use std::os::fd::OwnedFd;

const MAX_CRTCS: usize = 32;
const MAX_PLANES: usize = 128;
const MAX_PROPERTIES: usize = 64;
const DRM_MODE_OBJECT_PLANE: u32 = 0xEEEE_EEEE;
const DRM_PLANE_TYPE_PRIMARY: u64 = 1;
const DRM_MODE_ROTATE_0: u64 = 1;
const PROPERTY_NAMES: [&[u8]; 12] = [
    b"type",
    b"FB_ID",
    b"CRTC_ID",
    b"CRTC_X",
    b"CRTC_Y",
    b"CRTC_W",
    b"CRTC_H",
    b"SRC_X",
    b"SRC_Y",
    b"SRC_W",
    b"SRC_H",
    b"rotation",
];

#[repr(C)]
struct ClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Default)]
struct CardResources {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Default)]
struct PlaneResources {
    plane_id_ptr: u64,
    count_planes: u32,
}

#[repr(C)]
#[derive(Default)]
struct GetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    possible_crtcs: u32,
    gamma_size: u32,
    count_format_types: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Default)]
struct GetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

#[repr(C)]
struct ObjectProperties {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    object_id: u32,
    object_type: u32,
}

type Opcode = rustix::ioctl::Opcode;
const SET_CLIENT_CAP: Opcode = opcode::write::<ClientCap>(b'd', 0x0D);
const GET_RESOURCES: Opcode = opcode::read_write::<CardResources>(b'd', 0xA0);
const GET_PROPERTY: Opcode = opcode::read_write::<GetProperty>(b'd', 0xAA);
const GET_PLANE_RESOURCES: Opcode = opcode::read_write::<PlaneResources>(b'd', 0xB5);
const GET_PLANE: Opcode = opcode::read_write::<GetPlane>(b'd', 0xB6);
const GET_OBJECT_PROPERTIES: Opcode = opcode::read_write::<ObjectProperties>(b'd', 0xB9);

pub(super) struct PrimaryPlane {
    id: u32,
    properties: [u32; PROPERTY_NAMES.len()],
}

impl PrimaryPlane {
    pub(super) fn discover(device: &OwnedFd, crtc: u32) -> io::Result<Self> {
        let mut cap = ClientCap {
            capability: 3, // DRM_CLIENT_CAP_ATOMIC
            value: 1,
        };
        // SAFETY: SET_CLIENT_CAP takes one drm_set_client_cap; the setting is
        // scoped to this DRM file and enables reading atomic plane attributes.
        unsafe { ioctl(device, Updater::<SET_CLIENT_CAP, _>::new(&mut cap)) }
            .map_err(|error| source_context("enabling atomic KMS properties", error.into()))?;
        let crtc_bit = crtc_bit(device, crtc)?;
        let mut primary = None;
        for id in plane_ids(device)? {
            let mut plane = GetPlane {
                plane_id: id,
                ..GetPlane::default()
            };
            // SAFETY: GET_PLANE updates one drm_mode_get_plane; the zero
            // format count and pointer do not request the format array.
            unsafe { ioctl(device, Updater::<GET_PLANE, _>::new(&mut plane)) }
                .map_err(|error| source_context("identifying the KMS plane", error.into()))?;
            if plane.possible_crtcs & crtc_bit == 0 {
                continue;
            }
            if primary.is_some() {
                return Err(unsupported(
                    "the managed virtual CRTC has multiple possible planes",
                ));
            }
            primary = Some(Self::from_properties(device, id)?);
        }
        primary.ok_or_else(|| unsupported("the managed virtual CRTC has no primary plane"))
    }

    fn from_properties(device: &OwnedFd, id: u32) -> io::Result<Self> {
        let values = Properties::read(device, id, DRM_MODE_OBJECT_PLANE)?;
        let mut properties = [0; PROPERTY_NAMES.len()];
        for (property, value) in values.entries() {
            let name = property_name(device, property)?;
            let end = name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(name.len());
            let Some(index) = PROPERTY_NAMES.iter().position(|key| **key == name[..end]) else {
                continue;
            };
            if properties[index] != 0 {
                return Err(invalid_data(
                    "duplicate atomic property on the selected KMS plane",
                ));
            }
            if index == 0 && value != DRM_PLANE_TYPE_PRIMARY {
                return Err(unsupported(
                    "the managed virtual CRTC does not expose a primary plane",
                ));
            }
            properties[index] = property;
        }
        if properties.contains(&0) {
            return Err(unsupported(
                "the primary plane does not expose its complete atomic viewport",
            ));
        }
        Ok(Self { id, properties })
    }

    pub(super) fn check_viewport(
        &self,
        device: &OwnedFd,
        crtc: u32,
        framebuffer: u32,
        width: u32,
        height: u32,
    ) -> io::Result<bool> {
        let snapshot = Properties::read(device, self.id, DRM_MODE_OBJECT_PLANE)?;
        let mut values = [0; PROPERTY_NAMES.len()];
        for (value, id) in values.iter_mut().zip(self.properties) {
            *value = snapshot
                .entries()
                .find_map(|(property, value)| (property == id).then_some(value))
                .ok_or_else(|| invalid_data("an atomic viewport property disappeared"))?;
        }
        Ok(full_viewport(values, crtc, framebuffer, width, height))
    }
}

fn full_viewport(
    values: [u64; PROPERTY_NAMES.len()],
    crtc: u32,
    framebuffer: u32,
    width: u32,
    height: u32,
) -> bool {
    framebuffer != 0
        && values
            == [
                DRM_PLANE_TYPE_PRIMARY,
                framebuffer.into(),
                crtc.into(),
                0,
                0,
                width.into(),
                height.into(),
                0,
                0,
                u64::from(width) << 16,
                u64::from(height) << 16,
                DRM_MODE_ROTATE_0,
            ]
}

fn crtc_bit(device: &OwnedFd, crtc: u32) -> io::Result<u32> {
    let mut ids = [0; MAX_CRTCS];
    let mut resources = CardResources {
        crtc_id_ptr: ids.as_mut_ptr() as u64,
        count_crtcs: ids.len() as u32,
        ..CardResources::default()
    };
    // SAFETY: GET_RESOURCES can fill at most count_crtcs u32s in ids;
    // the other list pointers and counts are zero.
    unsafe { ioctl(device, Updater::<GET_RESOURCES, _>::new(&mut resources)) }
        .map_err(|error| source_context("enumerating the KMS CRTCs", error.into()))?;
    let ids = ids
        .get(..resources.count_crtcs as usize)
        .ok_or_else(|| invalid_data("the DRM CRTC inventory exceeds the scanout mask"))?;
    let index = ids.iter().position(|id| *id == crtc).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            "the selected virtual CRTC is unavailable",
        )
    })?;
    Ok(1 << index)
}

fn plane_ids(device: &OwnedFd) -> io::Result<Vec<u32>> {
    let mut ids = [0; MAX_PLANES];
    let mut resources = PlaneResources {
        plane_id_ptr: ids.as_mut_ptr() as u64,
        count_planes: ids.len() as u32,
    };
    // SAFETY: GET_PLANE_RESOURCES can fill at most count_planes u32s in ids.
    unsafe {
        ioctl(
            device,
            Updater::<GET_PLANE_RESOURCES, _>::new(&mut resources),
        )
    }
    .map_err(|error| source_context("enumerating the KMS planes", error.into()))?;
    let ids = ids
        .get(..resources.count_planes as usize)
        .ok_or_else(|| invalid_data("the DRM plane inventory exceeds the resource limit"))?;
    if ids.contains(&0) {
        return Err(invalid_data(
            "the DRM plane inventory contains an invalid ID",
        ));
    }
    Ok(ids.to_vec())
}

pub(super) struct Properties {
    count: usize,
    ids: [u32; MAX_PROPERTIES],
    values: [u64; MAX_PROPERTIES],
}

impl Properties {
    pub(super) fn read(device: &OwnedFd, object_id: u32, object_type: u32) -> io::Result<Self> {
        let mut properties = Self {
            count: 0,
            ids: [0; MAX_PROPERTIES],
            values: [0; MAX_PROPERTIES],
        };
        let mut args = ObjectProperties {
            props_ptr: properties.ids.as_mut_ptr() as u64,
            prop_values_ptr: properties.values.as_mut_ptr() as u64,
            count_props: MAX_PROPERTIES as u32,
            object_id,
            object_type,
        };
        // SAFETY: GET_OBJECT_PROPERTIES uses the two output buffers
        // belonging to properties, both with space for count_props entries.
        unsafe { ioctl(device, Updater::<GET_OBJECT_PROPERTIES, _>::new(&mut args)) }.map_err(
            |error| source_context("reading atomic KMS object properties", error.into()),
        )?;
        properties.count = args.count_props as usize;
        if properties.count > MAX_PROPERTIES {
            return Err(invalid_data(
                "the DRM plane property inventory exceeds the resource limit",
            ));
        }
        Ok(properties)
    }

    pub(super) fn entries(&self) -> impl Iterator<Item = (u32, u64)> + '_ {
        self.ids[..self.count]
            .iter()
            .copied()
            .zip(self.values.iter().copied())
    }
}

fn property_name(device: &OwnedFd, id: u32) -> io::Result<[u8; 32]> {
    Ok(property_identity(device, id)?.0)
}

pub(super) fn property_identity(device: &OwnedFd, id: u32) -> io::Result<([u8; 32], u32)> {
    let mut property = GetProperty {
        prop_id: id,
        ..GetProperty::default()
    };
    // SAFETY: GET_PROPERTY accepts one drm_mode_get_property; the extra
    // array pointers and counts are zero since only the name is used.
    unsafe { ioctl(device, Updater::<GET_PROPERTY, _>::new(&mut property)) }
        .map_err(|error| source_context("identifying an atomic KMS property", error.into()))?;
    Ok((property.name, property.flags))
}

fn unsupported(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_arch = "x86_64")]
    fn requests_match_linux_kms_headers() {
        assert_eq!(SET_CLIENT_CAP, 0x4010_640D);
        assert_eq!(GET_RESOURCES, 0xC040_64A0);
        assert_eq!(GET_PROPERTY, 0xC040_64AA);
        assert_eq!(GET_PLANE_RESOURCES, 0xC010_64B5);
        assert_eq!(GET_PLANE, 0xC020_64B6);
        assert_eq!(GET_OBJECT_PROPERTIES, 0xC020_64B9);
    }

    #[test]
    fn full_viewport_excludes_clipping_fractional_source_offsets_and_transforms() {
        let values = [1, 42, 73, 0, 0, 640, 480, 0, 0, 640 << 16, 480 << 16, 1];
        assert!(full_viewport(values, 73, 42, 640, 480));
        for index in 0..values.len() {
            let mut partial = values;
            partial[index] += 1;
            assert!(!full_viewport(partial, 73, 42, 640, 480));
        }
        assert!(!full_viewport(values, 73, 0, 640, 480));
        assert!(!full_viewport(values, 74, 42, 640, 480));
    }
}

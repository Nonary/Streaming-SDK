//! Read existing SDK-provided bindings, imports or draw inputs without loading code.
use super::*;
use std::{
    ffi::{CStr, CString, c_char, c_void},
    ptr,
};
use streaming_plugins::native::{KeyValue, with_settings};

#[repr(C)]
struct Supported {
    size: u32,
    id: *const c_char,
    contract: *const c_char,
    version: *const c_char,
    table: *const c_void,
    context: *mut c_void,
}
#[repr(C)]
struct Api {
    major: u32,
    size: u32,
}
#[repr(C)]
struct Image {
    kind: u32,
    width: u32,
    height: u32,
    colour: u32,
    name: *const c_char,
    id: u64,
    content: [f32; 4],
    texture: *mut c_void,
    view: *mut c_void,
}
unsafe extern "C" {
    fn streaming_setting(pairs: *const KeyValue, key: *const c_char) -> *const c_char;
    fn streaming_supported(
        storage: *const c_void,
        len: usize,
        index: u32,
        out: *mut *const Supported,
    ) -> i32;
    fn streaming_find_api(
        storage: *const c_void,
        len: usize,
        source: *const c_char,
        name: *const c_char,
        major: u32,
        size: u32,
        out: *mut *const Api,
    ) -> i32;
    fn streaming_image(
        storage: *const c_void,
        len: usize,
        selector: u32,
        by_kind: i32,
        name: *const c_char,
        out: *mut *const Image,
    ) -> i32;
}

// SAFETY: these fields must point to UTF-8 strings valid for the registered borrow.
unsafe fn string(p: *const c_char) -> Result<Option<String>> {
    if p.is_null() {
        return Ok(None);
    }
    Ok(Some(
        unsafe { CStr::from_ptr(p) }
            .to_str()
            .map_err(Error::invalid)?
            .to_owned(),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    resource: String,
    #[serde(default)]
    borrow: bool,
}
impl Query {
    fn reply(
        &self,
        peer: Option<&Peer>,
        event: &str,
        view: View<'_>,
        data: serde_json::Value,
    ) -> Result<Vec<u8>> {
        let bytes = json(data)?;
        if self.borrow {
            device::peer(peer)?.invoke_borrowed(event, &bytes, &[view])?;
        }
        Ok(bytes)
    }
}
fn found(status: i32) -> Result<bool> {
    match status {
        1 => Ok(true),
        0 => Ok(false),
        _ => Err(Error::invalid("invalid native array or record size")),
    }
}
pub(super) fn call(method: &str, input: &[u8], peer: Option<&Peer>) -> Result<Vec<u8>> {
    match method {
        "setting" => {
            let (config, key): (_, String) = parse(input)?;
            let key = CString::new(key).map_err(Error::invalid)?;
            // SAFETY: copy the matched string before with_settings releases its storage.
            with_settings(&config, |pairs| {
                json(unsafe { string(streaming_setting(pairs, key.as_ptr())) }?)
            })
            .map_err(Error::invalid)?
        }
        "supported" => {
            let (q, index): (Query, u32) = parse(input)?;
            let r = resource(&q.resource, "native.supported")?;
            let mut out = ptr::null();
            // SAFETY: registered M7SupportedV1 array with valid nested strings and tables.
            // The C helper checks size, alignment, stride and the selected index.
            if !found(unsafe {
                streaming_supported(device::pointer(&r), r.len(), index, &mut out)
            })? {
                return json(());
            }
            let item = unsafe { &*out };
            let value = unsafe {
                obj!({"id":string(item.id)?,"contract":string(item.contract)?,"version":string(item.version)?})
            };
            q.reply(
                peer,
                "native.supported",
                View::new(
                    "item",
                    "native.supported.item",
                    device::address(out)?,
                    item.size as usize,
                ),
                value,
            )
        }
        "find_api" => {
            let (q, source, name, major, size): (Query, String, String, u32, u32) = parse(input)?;
            let r = resource(&q.resource, "native.imports")?;
            let source = CString::new(source).map_err(Error::invalid)?;
            let name = CString::new(name).map_err(Error::invalid)?;
            let mut out = ptr::null();
            // SAFETY: only the host's existing M7ImportV1 array is searched. All
            // strings, matching tables and code remain live through the callback.
            if !found(unsafe {
                streaming_find_api(
                    device::pointer(&r),
                    r.len(),
                    source.as_ptr(),
                    name.as_ptr(),
                    major,
                    size,
                    &mut out,
                )
            })? {
                return json(());
            }
            let api = unsafe { &*out };
            q.reply(
                peer,
                "native.api",
                View::new(
                    "table",
                    "native.api.table",
                    device::address(out)?,
                    api.size as usize,
                ),
                obj!({"major":api.major,"size":api.size}),
            )
        }
        "image" | "find_image" => {
            let (q, backend, selector, name): (Query, u32, u32, Option<String>) =
                if method == "image" {
                    let (q, b, i) = parse(input)?;
                    (q, b, i, None)
                } else {
                    parse(input)?
                };
            let backend = device::backend(backend)?;
            let r = resource(&q.resource, &format!("draw.{backend}.frame"))?;
            let name = name.map(CString::new).transpose().map_err(Error::invalid)?;
            let mut out = ptr::null();
            // SAFETY: a registered M7DrawFrameV1 includes all declared images,
            // optional source IDs and GPU objects for the callback's lifetime.
            if !found(unsafe {
                streaming_image(
                    device::pointer(&r),
                    r.len(),
                    selector,
                    (method == "find_image").into(),
                    name.as_ref().map_or(ptr::null(), |n| n.as_ptr()),
                    &mut out,
                )
            })? {
                return json(());
            }
            let item = unsafe { &*out };
            let value = obj!({"kind":item.kind,"width":item.width,"height":item.height,"colour":item.colour,"name":unsafe{string(item.name)?},"id":item.id,"content":item.content});
            q.reply(
                peer,
                "native.image",
                View::new(
                    "image",
                    &format!("draw.{backend}.image"),
                    device::address(out)?,
                    size_of::<Image>(),
                ),
                value,
            )
        }
        _ => Err(Error::unsupported()),
    }
}

#[test]
fn lookup_scope_and_shape_checks() {
    #[repr(C)]
    struct Import {
        size: u32,
        source: *const c_char,
        release: *const c_char,
        name: *const c_char,
        version: *const c_char,
        table: *const Api,
    }
    #[repr(C)]
    struct Frame {
        size: u32,
        epoch: u32,
        id: u64,
        frame: *const FrameMeta,
        target: u64,
        now: u64,
        width: u32,
        height: u32,
        colour: u32,
        fresh: u32,
        picture: [f32; 8],
        context: *mut c_void,
        target_view: *mut c_void,
        images: *const Image,
        count: u32,
        stride: u32,
    }
    let peer = Peer::new(|event, _| {
        let (key, kind, len) = match event {
            "native.image" => ("image", "draw.opengl.image", size_of::<Image>()),
            "native.api" => ("table", "native.api.table", size_of::<Api>()),
            "native.supported" => ("item", "native.supported.item", size_of::<Supported>()),
            _ => return Err(Error::unsupported()),
        };
        assert_eq!(view(key, kind)?.1, len);
        Ok(vec![])
    });
    assert_eq!(
        call("setting", br#"[{"color":42},"color"]"#, None).unwrap(),
        br#""42""#
    );
    assert_eq!(
        call("setting", br#"[{},"missing"]"#, None).unwrap(),
        b"null"
    );
    let table = Api {
        major: 3,
        size: size_of::<Api>() as u32,
    };
    let array = Import {
        size: size_of::<Import>() as u32,
        source: c"local".as_ptr(),
        release: c"1".as_ptr(),
        name: c"draw".as_ptr(),
        version: c"3.0.0".as_ptr(),
        table: &table,
    };
    with_test_resource(
        "deps",
        "native.imports",
        device::address(&array).unwrap(),
        size_of_val(&array),
        (),
        || {
            let bytes = call(
                "find_api",
                br#"[{"resource":"deps","borrow":true},"local","draw",3,8]"#,
                Some(&peer),
            )
            .unwrap();
            assert_eq!(parse::<serde_json::Value>(&bytes).unwrap()["major"], 3);
            assert_eq!(
                call(
                    "find_api",
                    br#"[{"resource":"deps"},"local","draw",3,9]"#,
                    None
                )
                .unwrap(),
                b"null"
            );
            assert!(view("table", "native.api.table").is_err());
        },
    );
    let supported = Supported {
        size: size_of::<Supported>() as u32,
        id: c"core".as_ptr(),
        contract: c"video-draw/2".as_ptr(),
        version: ptr::null(),
        table: ptr::null(),
        context: ptr::null_mut(),
    };
    with_test_resource(
        "s",
        "native.supported",
        device::address(&supported).unwrap(),
        size_of_val(&supported),
        (),
        || {
            let bytes = call(
                "supported",
                br#"[{"resource":"s","borrow":true},0]"#,
                Some(&peer),
            )
            .unwrap();
            assert_eq!(parse::<serde_json::Value>(&bytes).unwrap()["id"], "core");
            assert_eq!(
                call("supported", br#"[{"resource":"s"},1]"#, None).unwrap(),
                b"null"
            );
        },
    );
    let image = Image {
        kind: 2,
        width: 1,
        height: 1,
        colour: 0,
        name: c"source".as_ptr(),
        id: 23,
        content: [0., 0., 1., 1.],
        texture: ptr::null_mut(),
        view: ptr::null_mut(),
    };
    let frame = Frame {
        size: size_of::<Frame>() as u32,
        epoch: 1,
        id: 0,
        frame: ptr::null(),
        target: 0,
        now: 0,
        width: 1,
        height: 1,
        colour: 0,
        fresh: 0,
        picture: [0.; 8],
        context: ptr::null_mut(),
        target_view: ptr::null_mut(),
        images: &image,
        count: 1,
        stride: size_of::<Image>() as u32,
    };
    with_test_resource(
        "f",
        "draw.opengl.frame",
        device::address(&frame).unwrap(),
        size_of_val(&frame),
        (),
        || {
            let bytes = call(
                "find_image",
                br#"[{"resource":"f","borrow":true},2,2,"source"]"#,
                Some(&peer),
            )
            .unwrap();
            assert_eq!(parse::<serde_json::Value>(&bytes).unwrap()["id"], 23);
            assert_eq!(
                call("image", br#"[{"resource":"f"},2,0]"#, None).unwrap(),
                bytes
            );
            assert_eq!(
                call("image", br#"[{"resource":"f"},2,1]"#, None).unwrap(),
                b"null"
            );
        },
    );
    with_test_resource(
        "f",
        "draw.opengl.frame",
        device::address(&frame).unwrap(),
        1,
        (),
        || {
            assert!(call("image", br#"[{"resource":"f"},2,0]"#, None).is_err());
        },
    );
}

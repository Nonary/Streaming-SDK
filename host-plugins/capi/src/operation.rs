//! FFI for the existing operation resolver. Callbacks never receive a continuation.
use super::{
    Manager, Result, SettingsError, call, destroy, document, failed, handle, invalid, reply, text,
};
use manager::{
    operation::{Active, Builder, Next, Operation},
    sdk::{
        logging::{FailureAction, Logger, Warning},
        outcome::Decision,
        settings::{Field, Snapshot},
        stream::ProviderResult,
    },
};
use serde_json::json;
use std::{
    cell::{RefCell, RefMut},
    ffi::{CString, c_char, c_void},
    ptr::null_mut,
    thread::{self, ThreadId},
};

type Open = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type Close = unsafe extern "C" fn(*mut c_void);
type Invoke = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;

#[repr(C)]
pub struct Plugin {
    id: *const c_char,
    title: *const c_char,
    fields_json: *const c_char,
    open: Option<Open>,
    close: Option<Close>,
    before: Option<Invoke>,
    after: Option<Invoke>,
    replace: Option<Invoke>,
}

// Pass the pointer unchanged. Preserve a native failure code even through
// several Rust decorators, without putting it into public diagnostics.
struct Item {
    data: *mut c_void,
    failure: i32,
}

impl Item {
    fn invoke(&mut self, callback: Invoke, context: *mut c_void) -> ProviderResult<bool> {
        match unsafe { callback(context, self.data) } {
            0 => Ok(true),
            1 => Ok(false),
            code => {
                self.failure = code.min(-1);
                Err("host callback failed".into())
            }
        }
    }
}

pub struct Definition(Operation<Item, bool, *const c_void>);
type Running = Active<'static, Item, bool>;

pub struct Stream {
    thread: ThreadId,
    active: RefCell<Running>,
}

// Only function pointers are stored in the shared definition. All foreign
// state is constructed, invoked and released on the stream's opening thread.
struct State {
    data: *mut c_void,
    close: Option<Close>,
    logger: Logger,
}

impl State {
    fn start(
        snapshot: &Snapshot,
        session: *const c_void,
        open: Option<Open>,
        close: Option<Close>,
        logger: &Logger,
    ) -> ProviderResult<Self> {
        let mut data = null_mut();
        if let Some(open) = open {
            let json = CString::new(serde_json::to_vec(snapshot)?)?;
            data = unsafe { open(json.as_ptr(), session) };
            if data.is_null() {
                return Err("host callback initialization failed".into());
            }
        }
        Ok(Self {
            data,
            close,
            logger: logger.clone(),
        })
    }

    fn invoke(
        &self,
        callback: Invoke,
        item: &mut Item,
        decision: &mut Decision,
    ) -> ProviderResult<bool> {
        item.invoke(callback, self.data).inspect_err(|_| {
            *decision = Decision::explained(
                &self.logger,
                Warning::new(
                    "Host plugin callback failed",
                    "The linked implementation returned an error",
                    "Discard this item. The application chooses how to recover.",
                )
                .for_operation("operation.call", FailureAction::FailOperation),
            );
        })
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(close) = self.close {
            unsafe { close(self.data) };
        }
    }
}

unsafe fn attach(builder: &mut Builder<Item, bool, *const c_void>, plugin: &Plugin) -> Result<()> {
    let id = unsafe { text(plugin.id)? };
    let title = unsafe { text(plugin.title)? };
    let fields: Vec<Field> = if plugin.fields_json.is_null() {
        vec![]
    } else {
        serde_json::from_str(unsafe { document(plugin.fields_json)? })
            .map_err(|_| SettingsError::InvalidSchema)?
    };
    let (open, close) = (plugin.open, plugin.close);
    if open.is_some() != close.is_some() {
        return Err(invalid("supply both open and close or neither"));
    }
    match (plugin.replace, plugin.before, plugin.after) {
        (Some(replace), None, None) => {
            builder.replace_for(id, title, fields, move |snapshot, context, session| {
                let state = State::start(snapshot, *session, open, close, context.logger())?;
                Ok(move |item: &mut Item, decision: &mut Decision| {
                    let delivered = state.invoke(replace, item, decision)?;
                    decision.fulfill(Ok(delivered))
                })
            })?;
        }
        (None, before, after) if before.is_some() || after.is_some() => {
            builder.decorate_for(id, title, fields, move |snapshot, context, session| {
                let state = State::start(snapshot, *session, open, close, context.logger())?;
                Ok(
                    move |item: &mut Item, next: Next<'_, Item, bool>, decision: &mut Decision| {
                        if let Some(before) = before
                            && !state.invoke(before, item, decision)?
                        {
                            return decision.fulfill(Ok(false));
                        }
                        let delivered = next.call(item)?;
                        if delivered
                            && let Some(after) = after
                            && !state.invoke(after, item, decision)?
                        {
                            *decision = Decision::explained(
                                &state.logger,
                                Warning::new(
                                    "A host decorator withheld the output",
                                    "The return callback reported idle after delivery",
                                    "The application receives no item for this call",
                                )
                                .for_operation("operation.call", FailureAction::Degrade),
                            );
                            return Ok(false);
                        }
                        // A transparent wrapper inherits the downstream decision.
                        Ok(delivered)
                    },
                )
            })?;
        }
        _ => {
            return Err(invalid(
                "supply either a replacement or decorator callbacks",
            ));
        }
    }
    Ok(())
}

/// # Safety
/// Provide a live manager, NUL-terminated strings and count initialized
/// descriptors. Keep registered callback code loaded through the last close.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_register(
    manager: *const Manager,
    id: *const c_char,
    title: *const c_char,
    plugins: *const Plugin,
    count: usize,
) -> *mut Definition {
    call(null_mut(), || {
        let manager = unsafe { handle(manager)? };
        let mut builder = manager.operation_for(unsafe { text(id)? }, unsafe { text(title)? });
        builder.delivered_when(|delivered| *delivered);
        // At most 63 additional schema pages plus 63 alternate choices.
        if count > 126 {
            return Err(SettingsError::LimitExceeded.into());
        }
        if count != 0 {
            if plugins.is_null() || !plugins.is_aligned() {
                return Err(invalid("missing or misaligned plugin descriptors"));
            }
            for plugin in unsafe { std::slice::from_raw_parts(plugins, count) } {
                unsafe { attach(&mut builder, plugin)? };
            }
        }
        Ok(Box::into_raw(Box::new(Definition(builder.register()?))))
    })
}

/// # Safety
/// Transfer an idle definition from register exactly once or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_destroy(p: *mut Definition) {
    unsafe { destroy(p) }
}

/// # Safety
/// Supply a live definition. The application owns its callback and context
/// for this stream's lifetime and any non-null session value through this
/// open. Callbacks must never unwind across the ABI.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_open(
    p: *const Definition,
    owner: Option<Invoke>,
    context: *mut c_void,
    session: *const c_void,
) -> *mut Stream {
    call(null_mut(), || {
        let definition = unsafe { handle(p)? };
        let owner = owner.ok_or_else(|| invalid("missing application callback"))?;
        let active = definition
            .0
            .bind_for(&session, move |item| item.invoke(owner, context))
            .map_err(failed)?;
        Ok(Box::into_raw(Box::new(Stream {
            thread: thread::current().id(),
            active: RefCell::new(active),
        })))
    })
}

unsafe fn access<'a>(p: *const Stream) -> Result<RefMut<'a, Running>> {
    let stream = unsafe { handle(p)? };
    if stream.thread != thread::current().id() {
        return Err(invalid("use the thread that opened the operation"));
    }
    stream
        .active
        .try_borrow_mut()
        .map_err(|_| invalid("operation already in use"))
}

/// # Safety
/// Supply a live stream and an item valid for each callback until return.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_call(
    p: *mut Stream,
    data: *mut c_void,
) -> i32 {
    let mut item = Item { data, failure: -1 };
    let status = call(-1, || {
        let mut active = unsafe { access(p)? };
        let outcome = active.call(&mut item).map_err(failed)?;
        Ok(if outcome.result { 0 } else { 1 })
    });
    if status < 0 { item.failure } else { status }
}

/// # Safety
/// Supply a live idle stream on its opening thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_status(p: *const Stream) -> *mut c_char {
    call(null_mut(), || {
        let active = unsafe { access(p)? };
        let (id, revision) = active.selected();
        let decorators = active
            .decorators()
            .map(|(id, revision)| json!({ "id": id, "revision": revision }))
            .collect::<Vec<_>>();
        reply(serde_json::to_vec(&json!({
            "provider": id, "revision": revision, "decorators": decorators,
            "skipped": active.skipped().iter().map(|failure| &failure.id).collect::<Vec<_>>(),
            "closed": active.is_closed(),
        })))
    })
}

/// # Safety
/// Transfer an idle stream once on its opening thread or pass NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn streaming_host_plugins_operation_close(p: *mut Stream) -> i32 {
    call(-1, || {
        if !p.is_null() {
            // Keep the reentry guard until all foreign close callbacks return.
            unsafe { access(p)? }.close();
            drop(unsafe { Box::from_raw(p) });
        }
        Ok(0)
    })
}

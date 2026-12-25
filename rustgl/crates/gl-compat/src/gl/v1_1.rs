//! OpenGL 1.1 entry points.
//!
//! Part of the GL 1.1 module split: each version owns the calls it introduced, so any name can
//! be traced to the version that requires it. `EXPORTS` is asserted by a test, so a module
//! cannot claim a name that does not resolve to a real implementation.

use std::collections::HashMap;
use std::cell::Cell;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

// ---- display lists ----------------------------------------------------------------------
// The compatibility renderer records the immediate-mode geometry used by legacy model lists.

const GL_COMPILE: u32 = 0x1300;
const GL_COMPILE_AND_EXECUTE: u32 = 0x1301;
const GL_INVALID_ENUM: u32 = 0x0500;
const GL_INVALID_VALUE: u32 = 0x0501;
const GL_INVALID_OPERATION: u32 = 0x0502;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ListCommand {
    Begin(u32),
    End,
    Vertex([f32; 4]),
    Color([f32; 4]),
    TexCoord([f32; 2]),
    MultiTexCoord(u32, [f32; 2]),
    CallList(u32),
}

#[derive(Default)]
struct DisplayListGroup {
    lists: HashMap<u32, Vec<ListCommand>>,
}

type ListCompilation = Option<(u32, u32, Vec<ListCommand>)>;

/// Display-list objects are shared by EGL contexts in a share group; compilation itself is
/// context state. Keeping those two pieces separate prevents one context's open glNewList from
/// capturing commands issued by another while preserving shared glCallList behavior.
static LISTS: Mutex<Vec<(usize, DisplayListGroup)>> = Mutex::new(Vec::new());
static COMPILATIONS: Mutex<Vec<(usize, ListCompilation)>> = Mutex::new(Vec::new());

thread_local! {
    static REPLAY_DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct ReplayGuard;

impl ReplayGuard {
    fn enter() -> Self {
        REPLAY_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for ReplayGuard {
    fn drop(&mut self) {
        REPLAY_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

fn with_lists<R>(f: impl FnOnce(&mut DisplayListGroup) -> R) -> R {
    let group = crate::current_gl_share_group_key();
    let mut groups = LISTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, state)) = groups.iter_mut().find(|(seen, _)| *seen == group) {
        return f(state);
    }
    groups.push((group, DisplayListGroup::default()));
    f(&mut groups.last_mut().expect("just inserted display-list group").1)
}

fn with_compilation<R>(f: impl FnOnce(&mut ListCompilation) -> R) -> R {
    let context = crate::current_gl_context_key();
    let mut states = COMPILATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, compilation)) = states.iter_mut().find(|(seen, _)| *seen == context) {
        return f(compilation);
    }
    states.push((context, None));
    f(&mut states.last_mut().expect("just inserted display-list compilation state").1)
}

/// Records a command when compiling a list and returns whether it should execute now.
pub(crate) fn record_command(command: ListCommand) -> bool {
    if REPLAY_DEPTH.with(|depth| depth.get() != 0) {
        return true;
    }
    with_compilation(|compilation| {
        if let Some((_, mode, commands)) = compilation {
            commands.push(command);
            *mode == GL_COMPILE_AND_EXECUTE
        } else {
            true
        }
    })
}

fn replay_list(list: u32, depth: usize) {
    if depth >= 64 {
        crate::errors().set(GL_INVALID_OPERATION);
        return;
    }
    let commands = with_lists(|state| state.lists.get(&list).cloned());
    if let Some(commands) = commands {
        let _replay = ReplayGuard::enter();
        for command in commands {
            if let ListCommand::CallList(nested) = command {
                replay_list(nested, depth + 1);
            } else {
                crate::immediate::replay_list_command(command);
            }
        }
    }
}

static NEXT_LIST: AtomicU32 = AtomicU32::new(1);

#[no_mangle]
pub unsafe extern "C" fn glGenLists(range: i32) -> u32 {
    if range <= 0 {
        return 0;
    }
    NEXT_LIST.fetch_add(range as u32, Ordering::Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn glNewList(list: u32, mode: u32) {
    if list == 0 {
        crate::errors().set(GL_INVALID_VALUE);
        return;
    }
    if mode != GL_COMPILE && mode != GL_COMPILE_AND_EXECUTE {
        crate::errors().set(GL_INVALID_ENUM);
        return;
    }
    let started = with_compilation(|compilation| {
        if compilation.is_some() {
            false
        } else {
            *compilation = Some((list, mode, Vec::new()));
            true
        }
    });
    if !started {
        crate::errors().set(GL_INVALID_OPERATION);
    }
}

#[no_mangle]
pub unsafe extern "C" fn glEndList() {
    let compilation = with_compilation(|compilation| compilation.take());
    match compilation {
        Some((list, _, commands)) => {
            with_lists(|state| {
                state.lists.insert(list, commands);
            });
        }
        None => crate::errors().set(GL_INVALID_OPERATION),
    }
}

#[no_mangle]
pub unsafe extern "C" fn glCallList(list: u32) {
    if record_command(ListCommand::CallList(list)) {
        replay_list(list, 0);
    }
}

#[no_mangle]
pub unsafe extern "C" fn glDeleteLists(list: u32, range: i32) {
    if range < 0 {
        crate::errors().set(GL_INVALID_VALUE);
        return;
    }
    with_lists(|state| {
        for id in list..list.saturating_add(range as u32) {
            state.lists.remove(&id);
        }
    });
}

#[no_mangle]
pub unsafe extern "C" fn glIsList(list: u32) -> u8 {
    u8::from(with_lists(|state| state.lists.contains_key(&list)))
}

/// Drops context-local compilation state when an EGLContext is destroyed or its handle is reused.
pub(crate) fn reset_context(context: usize) {
    COMPILATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(seen, _)| *seen != context);
}

/// Drops display-list names when their share group no longer has any EGL contexts.
pub(crate) fn reset_share_group(group: usize) {
    LISTS.lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(seen, _)| *seen != group);
}

/// Display-list calls implemented by this compatibility layer.
pub const EXPORTS: &[&str] = &[
    "glGenLists", "glNewList", "glEndList", "glCallList", "glDeleteLists", "glIsList",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_mode_records_geometry_without_executing_it() {
        let _lock = crate::tests::global_test_lock();
        let id = 0x7fff_fff0;
        unsafe { glNewList(id, GL_COMPILE) };
        assert!(!record_command(ListCommand::Begin(0x0004)));
        assert!(!record_command(ListCommand::Vertex([1.0, 2.0, 3.0, 1.0])));
        unsafe { glEndList() };

        let commands = with_lists(|state| state.lists.get(&id).cloned().unwrap());
        assert_eq!(commands.len(), 2);
        unsafe { glDeleteLists(id, 1) };
    }

    #[test]
    fn compile_and_execute_keeps_called_lists_as_calls() {
        let _lock = crate::tests::global_test_lock();
        let source = 0x7fff_fff1;
        let caller = 0x7fff_fff2;
        unsafe { glNewList(source, GL_COMPILE) };
        assert!(!record_command(ListCommand::Color([1.0, 0.5, 0.25, 1.0])));
        unsafe { glEndList() };

        unsafe { glNewList(caller, GL_COMPILE_AND_EXECUTE) };
        unsafe { glCallList(source) };
        unsafe { glEndList() };
        let commands = with_lists(|state| state.lists.get(&caller).cloned().unwrap());
        assert_eq!(commands, vec![ListCommand::CallList(source)]);
        unsafe { glDeleteLists(source, 2) };
    }

    #[test]
    fn display_lists_are_shared_but_compilation_is_context_local() {
        let _lock = crate::tests::global_test_lock();
        let previous = crate::current_gl_context_key();
        let first = 0x1B11usize;
        let shared = 0x1B22usize;
        let isolated = 0x1B33usize;
        let list = 0x7fff_ff30;

        crate::reset_context_shadows(first);
        crate::reset_context_shadows(shared);
        crate::reset_context_shadows(isolated);
        crate::register_context_share_group(first, 0);
        crate::register_context_share_group(shared, first);
        crate::register_context_share_group(isolated, 0);

        crate::set_current_gl_context(first as *mut std::ffi::c_void);
        unsafe { glNewList(list, GL_COMPILE) };
        assert!(!record_command(ListCommand::Color([0.2, 0.4, 0.6, 1.0])));

        crate::set_current_gl_context(shared as *mut std::ffi::c_void);
        assert!(record_command(ListCommand::Vertex([1.0, 2.0, 3.0, 1.0])));
        assert_eq!(unsafe { glIsList(list) }, 0, "an unfinished list is not visible yet");

        crate::set_current_gl_context(first as *mut std::ffi::c_void);
        unsafe { glEndList() };
        crate::set_current_gl_context(shared as *mut std::ffi::c_void);
        assert_eq!(unsafe { glIsList(list) }, 1, "shared contexts see completed lists");
        crate::set_current_gl_context(isolated as *mut std::ffi::c_void);
        assert_eq!(unsafe { glIsList(list) }, 0, "unshared contexts do not see the list");

        crate::reset_context_shadows(first);
        crate::reset_context_shadows(shared);
        crate::reset_context_shadows(isolated);
        crate::set_current_gl_context(previous as *mut std::ffi::c_void);
    }
}

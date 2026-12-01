//! Call the desktop's FileChooser portal through the system session bus.

use std::{
    ffi::{CStr, CString, OsString, c_char, c_int, c_void},
    mem,
    os::unix::ffi::OsStringExt,
    path::PathBuf,
    ptr,
};

const SERVICE: &CStr = c"org.freedesktop.portal.Desktop";
const OBJECT: &CStr = c"/org/freedesktop/portal/desktop";
const CHOOSER: &CStr = c"org.freedesktop.portal.FileChooser";
const REQUEST: &CStr = c"org.freedesktop.portal.Request";
const NO_PORTAL: &str = "The desktop's native file chooser is unavailable.";
const INVALID_REPLY: &str = "The desktop's file chooser returned an invalid response.";

type Handle = *mut c_void;
type IterPtr = *mut MessageIter;

// Public DBusMessageIter ABI from dbus-message.h. Only libdbus accesses the fields.
#[repr(C)]
#[derive(Default)]
struct MessageIter {
    pointers: [Handle; 2],
    integers: [u32; 10],
    padding: [Handle; 2],
}

unsafe extern "C" {
    fn dlopen(name: *const c_char, flags: c_int) -> Handle;
    fn dlsym(library: Handle, name: *const c_char) -> Handle;
    fn dlclose(library: Handle) -> c_int;
}

struct Library(Handle);

impl Drop for Library {
    fn drop(&mut self) {
        // The library has no outstanding connections or messages at this point.
        unsafe { dlclose(self.0) };
    }
}

macro_rules! dbus_api {
    ($($name:ident($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        struct Dbus {
            _library: Library,
            $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)*
        }

        impl Dbus {
            fn load() -> Result<Self, &'static str> {
                // Open the desktop's existing D-Bus runtime. No toolkit is linked or launched.
                let library = unsafe { dlopen(c"libdbus-1.so.3".as_ptr(), 2) }; // RTLD_NOW
                if library.is_null() {
                    return Err(NO_PORTAL);
                }
                let library = Library(library);
                $(
                    let symbol = concat!(stringify!($name), "\0");
                    let $name = unsafe { dlsym(library.0, symbol.as_ptr().cast()) };
                    if $name.is_null() {
                        return Err(NO_PORTAL);
                    }
                    // dlsym returned the function with the exact public C signature below.
                    let $name = unsafe { mem::transmute::<Handle, unsafe extern "C" fn($($arg),*) $(-> $ret)?>($name) };
                )*
                Ok(Self { _library: library, $($name,)* })
            }
        }
    };
}

dbus_api! {
    dbus_bus_get_private(c_int, Handle) -> Handle;
    dbus_bus_add_match(Handle, *const c_char, Handle);
    dbus_bus_name_has_owner(Handle, *const c_char, Handle) -> u32;
    dbus_connection_set_exit_on_disconnect(Handle, u32);
    dbus_connection_close(Handle);
    dbus_connection_unref(Handle);
    dbus_connection_send_with_reply_and_block(Handle, Handle, c_int, Handle) -> Handle;
    dbus_connection_read_write(Handle, c_int) -> u32;
    dbus_connection_pop_message(Handle) -> Handle;
    dbus_message_new_method_call(*const c_char, *const c_char, *const c_char, *const c_char) -> Handle;
    dbus_message_unref(Handle);
    dbus_message_get_sender(Handle) -> *const c_char;
    dbus_message_get_path(Handle) -> *const c_char;
    dbus_message_is_signal(Handle, *const c_char, *const c_char) -> u32;
    dbus_message_iter_init_append(Handle, IterPtr);
    dbus_message_iter_append_basic(IterPtr, c_int, *const c_void) -> u32;
    dbus_message_iter_open_container(IterPtr, c_int, *const c_char, IterPtr) -> u32;
    dbus_message_iter_close_container(IterPtr, IterPtr) -> u32;
    dbus_message_iter_abandon_container_if_open(IterPtr, IterPtr);
    dbus_message_iter_init(Handle, IterPtr) -> u32;
    dbus_message_iter_get_arg_type(IterPtr) -> c_int;
    dbus_message_iter_get_basic(IterPtr, Handle);
    dbus_message_iter_next(IterPtr) -> u32;
    dbus_message_iter_recurse(IterPtr, IterPtr);
}

struct Connection<'a>(&'a Dbus, Handle);

impl Drop for Connection<'_> {
    fn drop(&mut self) {
        unsafe {
            (self.0.dbus_connection_close)(self.1);
            (self.0.dbus_connection_unref)(self.1);
        }
    }
}

struct Message<'a>(&'a Dbus, Handle);

impl Drop for Message<'_> {
    fn drop(&mut self) {
        unsafe { (self.0.dbus_message_unref)(self.1) };
    }
}

impl Dbus {
    fn append<T>(&self, iter: &mut MessageIter, kind: u8, value: &T) -> Result<(), &'static str> {
        let result = unsafe {
            (self.dbus_message_iter_append_basic)(iter, kind.into(), ptr::from_ref(value).cast())
        };
        (result != 0).then_some(()).ok_or(NO_PORTAL)
    }

    fn container(
        &self,
        iter: &mut MessageIter,
        kind: u8,
        signature: Option<&CStr>,
        write: impl FnOnce(&mut MessageIter) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let mut child = MessageIter::default();
        let signature = signature.map_or(ptr::null(), CStr::as_ptr);
        if unsafe {
            (self.dbus_message_iter_open_container)(iter, kind.into(), signature, &mut child)
        } == 0
        {
            return Err(NO_PORTAL);
        }
        match write(&mut child) {
            Ok(())
                if unsafe { (self.dbus_message_iter_close_container)(iter, &mut child) } != 0 =>
            {
                Ok(())
            }
            result => {
                unsafe { (self.dbus_message_iter_abandon_container_if_open)(iter, &mut child) };
                result.and(Err(NO_PORTAL))
            }
        }
    }

    fn read<T: Default>(&self, iter: &mut MessageIter, kind: u8) -> Result<T, &'static str> {
        if unsafe { (self.dbus_message_iter_get_arg_type)(iter) } != i32::from(kind) {
            return Err(INVALID_REPLY);
        }
        let mut value = T::default();
        unsafe { (self.dbus_message_iter_get_basic)(iter, ptr::from_mut(&mut value).cast()) };
        Ok(value)
    }

    fn next(&self, iter: &mut MessageIter) -> bool {
        unsafe { (self.dbus_message_iter_next)(iter) != 0 }
    }

    fn recurse(&self, iter: &mut MessageIter, kind: u8) -> Result<MessageIter, &'static str> {
        if unsafe { (self.dbus_message_iter_get_arg_type)(iter) } != i32::from(kind) {
            return Err(INVALID_REPLY);
        }
        let mut child = MessageIter::default();
        unsafe { (self.dbus_message_iter_recurse)(iter, &mut child) };
        Ok(child)
    }
}

pub(super) fn choose(save: bool, filters: &str) -> Result<Option<PathBuf>, &'static str> {
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|address| address.is_empty()) {
        return Err(NO_PORTAL);
    }
    let bus = Dbus::load()?;
    // The private connection, message pointers, and all iterators stay on this
    // thread. Messages own the borrowed C strings used to inspect their bodies.
    let connection = unsafe { (bus.dbus_bus_get_private)(0, ptr::null_mut()) };
    if connection.is_null() {
        return Err(NO_PORTAL);
    }
    let connection = Connection(&bus, connection);
    unsafe {
        (bus.dbus_connection_set_exit_on_disconnect)(connection.1, 0);
        // Subscribe before calling the portal. A fast response can arrive before its method reply.
        (bus.dbus_bus_add_match)(
            connection.1,
            c"type='signal',sender='org.freedesktop.portal.Desktop',interface='org.freedesktop.portal.Request',member='Response'".as_ptr(),
            ptr::null_mut(),
        );
    }
    let (method, title) = if save {
        (c"SaveFile", c"Save File")
    } else {
        (c"OpenFile", c"Open File")
    };
    let call = unsafe {
        (bus.dbus_message_new_method_call)(
            SERVICE.as_ptr(),
            OBJECT.as_ptr(),
            CHOOSER.as_ptr(),
            method.as_ptr(),
        )
    };
    if call.is_null() {
        return Err(NO_PORTAL);
    }
    let call = Message(&bus, call);
    let mut iter = MessageIter::default();
    unsafe { (bus.dbus_message_iter_init_append)(call.1, &mut iter) };
    bus.append(&mut iter, b's', &c"".as_ptr())?; // No parent identifier is required.
    bus.append(&mut iter, b's', &title.as_ptr())?;
    append_filters(&bus, &mut iter, filters)?;

    let reply = unsafe {
        (bus.dbus_connection_send_with_reply_and_block)(connection.1, call.1, 5000, ptr::null_mut())
    };
    if reply.is_null() {
        return Err(NO_PORTAL);
    }
    let reply = Message(&bus, reply);
    if unsafe { (bus.dbus_message_iter_init)(reply.1, &mut iter) } == 0 {
        return Err(INVALID_REPLY);
    }
    let handle: *const c_char = bus.read(&mut iter, b'o')?;
    let sender = unsafe { (bus.dbus_message_get_sender)(reply.1) };
    if handle.is_null() || sender.is_null() {
        return Err(INVALID_REPLY);
    }
    let mut portal_disconnected = false;
    loop {
        let incoming = unsafe { (bus.dbus_connection_pop_message)(connection.1) };
        if !incoming.is_null() {
            let incoming = Message(&bus, incoming);
            unsafe {
                if (bus.dbus_message_is_signal)(incoming.1, REQUEST.as_ptr(), c"Response".as_ptr())
                    != 0
                {
                    let path = (bus.dbus_message_get_path)(incoming.1);
                    let source = (bus.dbus_message_get_sender)(incoming.1);
                    if !path.is_null()
                        && !source.is_null()
                        && CStr::from_ptr(path) == CStr::from_ptr(handle)
                        && CStr::from_ptr(source) == CStr::from_ptr(sender)
                    {
                        return response(&bus, &incoming);
                    }
                }
            }
        } else {
            if portal_disconnected {
                return Err(NO_PORTAL);
            }
            // Only the process that accepted the request can answer it. Check
            // its unique bus name and drain any response queued during the check.
            portal_disconnected = unsafe {
                (bus.dbus_connection_read_write)(connection.1, 1000) == 0
                    || (bus.dbus_bus_name_has_owner)(connection.1, sender, ptr::null_mut()) == 0
            };
        }
    }
}

fn append_filters(bus: &Dbus, iter: &mut MessageIter, filters: &str) -> Result<(), &'static str> {
    bus.container(iter, b'a', Some(c"{sv}"), |options| {
        bus.container(options, b'e', None, |option| {
            bus.append(option, b's', &c"filters".as_ptr())?;
            bus.container(option, b'v', Some(c"a(sa(us))"), |variant| {
                bus.container(variant, b'a', Some(c"(sa(us))"), |array| {
                    let mut fields = filters.split_terminator('\0');
                    while let (Some(label), Some(glob)) = (fields.next(), fields.next()) {
                        let label = CString::new(label).map_err(|_| NO_PORTAL)?;
                        // Windows-style filters separate several globs with ';'.
                        let globs = glob
                            .split(';')
                            .map(|glob| CString::new(if glob == "*.*" { "*" } else { glob }))
                            .collect::<Result<Vec<_>, _>>()
                            .map_err(|_| NO_PORTAL)?;
                        bus.container(array, b'r', None, |filter| {
                            bus.append(filter, b's', &label.as_ptr())?;
                            bus.container(filter, b'a', Some(c"(us)"), |patterns| {
                                for glob in &globs {
                                    bus.container(patterns, b'r', None, |pattern| {
                                        bus.append(pattern, b'u', &0_u32)?; // Glob filter.
                                        bus.append(pattern, b's', &glob.as_ptr())
                                    })?;
                                }
                                Ok(())
                            })
                        })?;
                    }
                    Ok(())
                })
            })
        })
    })
}

fn response(bus: &Dbus, message: &Message<'_>) -> Result<Option<PathBuf>, &'static str> {
    let mut iter = MessageIter::default();
    if unsafe { (bus.dbus_message_iter_init)(message.1, &mut iter) } == 0 {
        return Err(INVALID_REPLY);
    }
    match bus.read::<u32>(&mut iter, b'u')? {
        0 => {}
        1 => return Ok(None),
        _ => return Err("The desktop could not open its native file chooser."),
    }
    bus.next(&mut iter);
    let mut options = bus.recurse(&mut iter, b'a')?;
    loop {
        let mut option = bus.recurse(&mut options, b'e')?;
        let key: *const c_char = bus.read(&mut option, b's')?;
        if !key.is_null() && unsafe { CStr::from_ptr(key) } == c"uris" {
            bus.next(&mut option);
            let mut variant = bus.recurse(&mut option, b'v')?;
            let mut files = bus.recurse(&mut variant, b'a')?;
            let uri: *const c_char = bus.read(&mut files, b's')?;
            if uri.is_null() || bus.next(&mut files) {
                return Err(INVALID_REPLY);
            }
            return local_uri(unsafe { CStr::from_ptr(uri) }.to_bytes()).map(Some);
        }
        if !bus.next(&mut options) {
            return Err(INVALID_REPLY);
        }
    }
}

fn local_uri(uri: &[u8]) -> Result<PathBuf, &'static str> {
    let path = uri.strip_prefix(b"file://").ok_or(INVALID_REPLY)?;
    let mut encoded = path.strip_prefix(b"localhost").unwrap_or(path);
    if !encoded.starts_with(b"/") {
        return Err(INVALID_REPLY);
    }
    let mut bytes = Vec::with_capacity(encoded.len());
    while let Some((&byte, remaining)) = encoded.split_first() {
        encoded = remaining;
        if byte == b'%' {
            let escape = encoded.get(..2).ok_or(INVALID_REPLY)?;
            if !escape.iter().all(u8::is_ascii_hexdigit) {
                return Err(INVALID_REPLY);
            }
            let digits = std::str::from_utf8(escape).map_err(|_| INVALID_REPLY)?;
            let decoded = u8::from_str_radix(digits, 16).map_err(|_| INVALID_REPLY)?;
            if decoded == 0 {
                return Err(INVALID_REPLY);
            }
            bytes.push(decoded);
            encoded = &encoded[2..];
        } else {
            bytes.push(byte);
        }
    }
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn portal_file_uris_preserve_local_file_names() {
        assert_eq!(
            local_uri(b"file:///tmp/a%20b%23c").unwrap().as_os_str(),
            "/tmp/a b#c"
        );
        assert_eq!(
            local_uri(b"file://localhost/tmp/%FF")
                .unwrap()
                .as_os_str()
                .as_bytes(),
            b"/tmp/\xff"
        );
        for invalid in [
            b"file://remote/tmp".as_slice(),
            b"https://example.org/",
            b"file:///tmp/%00",
            b"file:///tmp/%z0",
            b"file:///tmp/%+1",
        ] {
            assert!(local_uri(invalid).is_err());
        }
    }
}

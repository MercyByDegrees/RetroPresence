use crate::config::{NAME, VERSION, wide};
use std::{ffi::c_void, io, ptr};
use windows_sys::Win32::Networking::WinHttp::*;

struct Handle(*mut c_void);

impl Handle {
    fn new(value: *mut c_void) -> io::Result<Self> {
        if value.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(value))
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

pub struct Session(Handle);

pub struct Response<'session> {
    request: Handle,
    _connection: Handle,
    _session: &'session Session,
    pub status: u32,
}

impl Session {
    pub fn new() -> io::Result<Self> {
        let agent = wide(&format!("{NAME}/{VERSION}"));
        let session = Handle::new(unsafe {
            WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                ptr::null(),
                ptr::null(),
                0,
            )
        })?;
        check(unsafe { WinHttpSetTimeouts(session.0, 5000, 5000, 6000, 6000) })?;
        Ok(Self(session))
    }

    pub fn get(&self, host: &str, path: &str, headers: &str) -> io::Result<Response<'_>> {
        let host = wide(host);
        let path = wide(path);
        let method = wide("GET");
        let headers = wide(headers);
        let connection = Handle::new(unsafe { WinHttpConnect(self.0.0, host.as_ptr(), 443, 0) })?;
        let request = Handle::new(unsafe {
            WinHttpOpenRequest(
                connection.0,
                method.as_ptr(),
                path.as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null(),
                WINHTTP_FLAG_SECURE,
            )
        })?;
        // Every request stays on its explicit HTTPS host. Callers decide whether to follow a redirect.
        let redirect = WINHTTP_OPTION_REDIRECT_POLICY_NEVER;
        check(unsafe {
            WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_REDIRECT_POLICY,
                (&redirect as *const u32).cast(),
                4,
            )
        })?;
        check(unsafe {
            WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                (headers.len() - 1) as u32,
                ptr::null(),
                0,
                0,
                0,
            )
        })?;
        check(unsafe { WinHttpReceiveResponse(request.0, ptr::null_mut()) })?;
        let mut status = 0u32;
        let mut size = 4u32;
        check(unsafe {
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                ptr::null(),
                (&mut status as *mut u32).cast(),
                &mut size,
                ptr::null_mut(),
            )
        })?;
        Ok(Response {
            request,
            _connection: connection,
            _session: self,
            status,
        })
    }
}

impl Response<'_> {
    pub fn location(&self) -> io::Result<String> {
        let mut target = [0u16; 8192];
        let mut size = std::mem::size_of_val(&target) as u32;
        check(unsafe {
            WinHttpQueryHeaders(
                self.request.0,
                WINHTTP_QUERY_LOCATION,
                ptr::null(),
                target.as_mut_ptr().cast(),
                &mut size,
                ptr::null_mut(),
            )
        })?;
        String::from_utf16(&target[..(size as usize / 2)]).map_err(io::Error::other)
    }

    pub fn body(&self, max: usize) -> io::Result<Vec<u8>> {
        let mut body = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            let mut length = 0u32;
            check(unsafe {
                WinHttpReadData(
                    self.request.0,
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    &mut length,
                )
            })?;
            if length == 0 {
                return Ok(body);
            }
            if body.len() + length as usize > max {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response was too large",
                ));
            }
            body.extend_from_slice(&buffer[..length as usize]);
        }
    }
}

fn check(status: i32) -> io::Result<()> {
    if status == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

//! Standard Discord RPC framing over the numbered Windows named pipes.

use crate::config::wide;
use serde_json::{Value, json};
use std::{
    io, ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
        WAIT_OBJECT_0,
    },
    Storage::FileSystem::{CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;
const MAX_PAYLOAD: usize = 1024 * 1024;
const EXCHANGE_TIME: Duration = Duration::from_secs(2);

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct Rpc {
    pipe: Handle,
    nonce: u64,
}

impl Rpc {
    pub fn publish(client_id: &str, activity: &Value) -> io::Result<Self> {
        Self::publish_to(
            (0..10).map(|index| format!(r"\\.\pipe\discord-ipc-{index}")),
            client_id,
            activity,
        )
    }

    fn publish_to(
        names: impl IntoIterator<Item = String>,
        client_id: &str,
        activity: &Value,
    ) -> io::Result<Self> {
        let deadline = Instant::now() + 3 * EXCHANGE_TIME;
        for name in names {
            if Instant::now() >= deadline {
                break;
            }
            if let Ok(mut connection) = Self::connect_to(&name, client_id)
                && connection.set_activity(Some(activity)).is_ok()
            {
                return Ok(connection);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "No usable Discord or Yapfast RPC pipe",
        ))
    }

    fn connect_to(name: &str, client_id: &str) -> io::Result<Self> {
        let pipe = unsafe {
            CreateFileW(
                wide(name).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if pipe == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let rpc = Self {
            pipe: Handle(pipe),
            nonce: 0,
        };
        let deadline = Instant::now() + EXCHANGE_TIME;
        rpc.send(
            HANDSHAKE,
            &json!({"v": 1, "client_id": client_id}),
            deadline,
        )?;
        let message = rpc.receive_reply(deadline)?;
        if message["evt"] == "READY" {
            Ok(rpc)
        } else {
            Err(invalid_reply())
        }
    }

    pub fn set_activity(&mut self, activity: Option<&Value>) -> io::Result<()> {
        self.nonce = self.nonce.wrapping_add(1);
        let nonce = self.nonce.to_string();
        let deadline = Instant::now() + EXCHANGE_TIME;
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": {"pid": std::process::id(), "activity": activity},
            "nonce": nonce,
        });
        self.send(FRAME, &payload, deadline)?;
        loop {
            let message = self.receive_reply(deadline)?;
            if message["nonce"] == nonce {
                return if message["evt"] == "ERROR" {
                    Err(invalid_reply())
                } else {
                    Ok(())
                };
            }
        }
    }

    fn send(&self, opcode: u32, message: &Value, deadline: Instant) -> io::Result<()> {
        let body = serde_json::to_vec(message).map_err(io::Error::other)?;
        self.send_raw(opcode, &body, deadline)
    }

    fn send_raw(&self, opcode: u32, body: &[u8], deadline: Instant) -> io::Result<()> {
        let mut packet = Vec::with_capacity(8 + body.len());
        packet.extend_from_slice(&opcode.to_le_bytes());
        packet.extend_from_slice(&(body.len() as u32).to_le_bytes());
        packet.extend_from_slice(body);
        self.transfer(&mut packet, true, deadline)
    }

    fn receive_reply(&self, deadline: Instant) -> io::Result<Value> {
        loop {
            let mut header = [0u8; 8];
            self.transfer(&mut header, false, deadline)?;
            let opcode = u32::from_le_bytes(header[..4].try_into().unwrap());
            let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
            if length > MAX_PAYLOAD {
                return Err(invalid_reply());
            }
            let mut body = vec![0u8; length];
            self.transfer(&mut body, false, deadline)?;
            match opcode {
                FRAME => return serde_json::from_slice(&body).map_err(io::Error::other),
                PING => self.send_raw(PONG, &body, deadline)?,
                CLOSE => {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "RPC peer closed the connection",
                    ));
                }
                _ => return Err(invalid_reply()),
            }
        }
    }

    fn transfer(&self, mut bytes: &mut [u8], write: bool, deadline: Instant) -> io::Result<()> {
        while !bytes.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(timed_out());
            }
            let event = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if event.is_null() {
                return Err(io::Error::last_os_error());
            }
            let event = Handle(event);
            let mut overlapped = OVERLAPPED {
                hEvent: event.0,
                ..Default::default()
            };
            let mut processed = 0u32;
            let ok = unsafe {
                if write {
                    WriteFile(
                        self.pipe.0,
                        bytes.as_ptr(),
                        bytes.len() as u32,
                        &mut processed,
                        &mut overlapped,
                    )
                } else {
                    ReadFile(
                        self.pipe.0,
                        bytes.as_mut_ptr(),
                        bytes.len() as u32,
                        &mut processed,
                        &mut overlapped,
                    )
                }
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                    return Err(error);
                }
                let status =
                    unsafe { WaitForSingleObject(event.0, remaining.as_millis().max(1) as u32) };
                if status != WAIT_OBJECT_0 {
                    // Drain cancellation before releasing OVERLAPPED or its buffer.
                    unsafe {
                        CancelIoEx(self.pipe.0, &overlapped);
                        GetOverlappedResult(self.pipe.0, &overlapped, &mut processed, 1);
                    }
                    return Err(timed_out());
                }
                if unsafe { GetOverlappedResult(self.pipe.0, &overlapped, &mut processed, 0) } == 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            if processed == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RPC pipe stopped transferring data",
                ));
            }
            bytes = &mut bytes[processed as usize..];
        }
        Ok(())
    }
}

fn invalid_reply() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The RPC peer returned an invalid response",
    )
}
fn timed_out() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "The RPC peer did not reply in time",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::File,
        io::{Read, Write},
        os::windows::io::FromRawHandle,
        sync::mpsc,
        thread,
    };
    use windows_sys::Win32::{
        Foundation::ERROR_PIPE_CONNECTED,
        Storage::FileSystem::PIPE_ACCESS_DUPLEX,
        System::Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        },
    };

    fn read(pipe: &mut File, expected: u32) -> Value {
        let mut head = [0u8; 8];
        pipe.read_exact(&mut head).unwrap();
        assert_eq!(u32::from_le_bytes(head[..4].try_into().unwrap()), expected);
        let mut body = vec![0u8; u32::from_le_bytes(head[4..].try_into().unwrap()) as usize];
        pipe.read_exact(&mut body).unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    fn send_fragments(pipe: &mut File, opcode: u32, payload: &Value) {
        let body = serde_json::to_vec(payload).unwrap();
        pipe.write_all(&opcode.to_le_bytes()).unwrap();
        thread::sleep(Duration::from_millis(10));
        pipe.write_all(&(body.len() as u32).to_le_bytes()).unwrap();
        pipe.write_all(&body).unwrap();
    }

    #[test]
    fn handles_byte_pipe_fragments_ping_unicode_and_clear() {
        let name = format!(r"\\.\pipe\retropresence-test-{}", std::process::id());
        let server_name = name.clone();
        let (ready, receive) = mpsc::channel();
        let server = thread::spawn(move || {
            let raw = unsafe {
                CreateNamedPipeW(
                    wide(&server_name).as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    4096,
                    4096,
                    0,
                    ptr::null(),
                )
            };
            assert_ne!(raw, INVALID_HANDLE_VALUE);
            ready.send(()).unwrap();
            let connected = unsafe { ConnectNamedPipe(raw, ptr::null_mut()) };
            assert!(
                connected != 0
                    || io::Error::last_os_error().raw_os_error()
                        == Some(ERROR_PIPE_CONNECTED as i32)
            );
            let mut pipe = unsafe { File::from_raw_handle(raw) };
            assert_eq!(read(&mut pipe, HANDSHAKE)["client_id"], "1234");
            send_fragments(&mut pipe, FRAME, &json!({"evt":"READY","cmd":"DISPATCH"}));
            let activity = read(&mut pipe, FRAME);
            assert_eq!(activity["args"]["activity"]["name"], "Test Game 🏆");
            send_fragments(&mut pipe, PING, &json!({"test": 1}));
            assert_eq!(read(&mut pipe, PONG)["test"], 1);
            send_fragments(&mut pipe, FRAME, &json!({"nonce":activity["nonce"]}));
            let clear = read(&mut pipe, FRAME);
            assert!(clear["args"]["activity"].is_null());
            send_fragments(&mut pipe, FRAME, &json!({"nonce":clear["nonce"]}));
        });
        receive.recv_timeout(EXCHANGE_TIME).unwrap();
        let missing = format!("{name}-missing");
        let mut rpc =
            Rpc::publish_to([missing, name], "1234", &json!({"name": "Test Game 🏆"})).unwrap();
        rpc.set_activity(None).unwrap();
        server.join().unwrap();
    }
}

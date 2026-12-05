use super::{active_console, token_sid};
use anyhow::{bail, ensure, Result};
use std::{
    fs::File,
    io::{Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::w,
    Win32::{
        Foundation::{
            LocalFree, BOOL, ERROR_NO_DATA, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING, HANDLE,
            HLOCAL,
        },
        Security::{
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
                SE_KERNEL_OBJECT,
            },
            IsWellKnownSid, RevertToSelf, WinLocalSystemSid, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_SHARE_MODE, OPEN_EXISTING,
            PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        },
        System::{
            Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe,
                GetNamedPipeClientSessionId, ImpersonateNamedPipeClient, PeekNamedPipe,
                PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
            },
            Threading::{GetCurrentThread, OpenThreadToken},
        },
    },
};
use zeroize::Zeroizing;

pub const SCAN: u8 = 1;
pub const ENROLL: u8 = 2;
pub const REMOVE: u8 = 3;
pub const SETTINGS: u8 = 4;
pub const STATUS: u8 = 5;
pub const REJECT: u8 = 6;
pub const SYSTEM_SID: &str = "S-1-5-18";
const LIMIT: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const PIPE: windows::core::PCWSTR = w!(r"\\.\pipe\FaceID-04");
// SYNCHRONIZE | READ_CONTROL | FILE_READ_ATTRIBUTES | FILE_READ_DATA | FILE_WRITE_DATA.
// 尤其不要授予 FILE_CREATE_PIPE_INSTANCE。
const CLIENT_ACCESS: u32 = 0x120083;

pub struct Client {
    pub session: u32,
    pub sid: String,
}

pub struct Server(File);

impl Server {
    pub fn new() -> Result<Self> {
        unsafe {
            let mut security = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("O:SYD:P(A;;GA;;;SY)(A;;0x120083;;;IU)S:(ML;;NW;;;ME)"),
                1,
                &mut security,
                None,
            )?;
            let attrs = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: security.0,
                bInheritHandle: BOOL(0),
            };
            let pipe = CreateNamedPipeW(
                PIPE,
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                LIMIT as u32 + 4,
                LIMIT as u32 + 4,
                0,
                Some(&attrs),
            );
            let error = windows::core::Error::from_win32();
            let _ = LocalFree(HLOCAL(security.0));
            if pipe.is_invalid() {
                return Err(error.into());
            }
            Ok(Self(File::from_raw_handle(pipe.0)))
        }
    }

    pub fn serve(
        &mut self,
        handle: impl FnOnce(Client, u8, &[u8]) -> Result<Zeroizing<Vec<u8>>>,
    ) -> Result<()> {
        let pipe = HANDLE(self.0.as_raw_handle());
        match unsafe { ConnectNamedPipe(pipe, None) } {
            Ok(()) => {
                // 非阻塞连接的首次成功也可能只表示管道进入监听。
                if unsafe { GetNamedPipeClientSessionId(pipe, &mut 0) }.is_err() {
                    return Ok(());
                }
            }
            Err(error) if error.code() == ERROR_PIPE_LISTENING.to_hresult() => {
                thread::sleep(Duration::from_millis(40));
                return Ok(());
            }
            Err(error) if error.code() == ERROR_NO_DATA.to_hresult() => {
                unsafe { DisconnectNamedPipe(pipe)? };
                return Ok(());
            }
            Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
            Err(error) => return Err(error.into()),
        }
        let result = self.respond(pipe, handle);
        unsafe {
            let _ = DisconnectNamedPipe(pipe);
        }
        result
    }

    fn respond(
        &mut self,
        pipe: HANDLE,
        handle: impl FnOnce(Client, u8, &[u8]) -> Result<Zeroizing<Vec<u8>>>,
    ) -> Result<()> {
        let packet = read_packet(&mut self.0, IO_TIMEOUT)?;
        // 命名管道模拟令牌对应刚读入数据的客户端。
        let client = identity(pipe)?;
        let (&command, data) = packet
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty request"))?;
        match handle(client, command, data) {
            Ok(data) => write_packet(&mut self.0, 0, &data)?,
            Err(error) => write_packet(&mut self.0, 1, error.to_string().as_bytes())?,
        }
        // 有界等待客户端读完，避免断开时丢数据或被 FlushFileBuffers 无限阻塞。
        wait_bytes(pipe, 1, IO_TIMEOUT)
    }
}

fn identity(pipe: HANDLE) -> Result<Client> {
    let mut session = 0;
    unsafe {
        GetNamedPipeClientSessionId(pipe, &mut session)?;
        ensure!(active_console(session), "仅支持当前本机控制台。");
        ImpersonateNamedPipeClient(pipe)?;
        let mut token = HANDLE::default();
        let result = OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token);
        if RevertToSelf().is_err() {
            std::process::abort();
        }
        result?;
        let token = OwnedHandle::from_raw_handle(token.0);
        Ok(Client {
            session,
            sid: token_sid(HANDLE(token.as_raw_handle()))?,
        })
    }
}

pub fn call(command: u8, data: &[u8], timeout: Duration) -> Result<Zeroizing<Vec<u8>>> {
    let deadline = Instant::now() + timeout;
    let mut file = loop {
        let pipe = unsafe {
            CreateFileW(
                PIPE,
                CLIENT_ACCESS,
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                HANDLE::default(),
            )
        };
        match pipe {
            Ok(pipe) => {
                let file = unsafe { File::from_raw_handle(pipe.0) };
                check_owner(pipe)?;
                break file;
            }
            Err(error) if Instant::now() >= deadline => {
                bail!("无法连接 FaceID 后台服务。Windows 错误：{error}");
            }
            Err(_) => {}
        }
        thread::sleep(Duration::from_millis(60));
    };
    // 只有验证服务端管道由 LocalSystem 拥有之后才发送凭据。
    write_packet(&mut file, command, data)?;
    let packet = read_packet(
        &mut file,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let _ = file.write_all(&[0]);
    match packet.split_first() {
        Some((&0, data)) => Ok(Zeroizing::new(data.to_vec())),
        Some((&1, data)) => bail!("{}", String::from_utf8_lossy(data)),
        _ => bail!("FaceID 服务响应无效。"),
    }
}

fn check_owner(pipe: HANDLE) -> Result<()> {
    unsafe {
        let mut owner = PSID::default();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        GetSecurityInfo(
            pipe,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
        .ok()?;
        let is_system = IsWellKnownSid(owner, WinLocalSystemSid).as_bool();
        let _ = LocalFree(HLOCAL(descriptor.0));
        ensure!(is_system, "FaceID 服务身份无效。");
        Ok(())
    }
}

fn write_packet(file: &mut File, code: u8, data: &[u8]) -> Result<()> {
    ensure!(data.len() < LIMIT, "FaceID 消息过长。");
    let mut packet = Zeroizing::new(Vec::with_capacity(data.len() + 5));
    packet.extend_from_slice(&((data.len() + 1) as u32).to_le_bytes());
    packet.push(code);
    packet.extend_from_slice(data);
    file.write_all(&packet)?;
    Ok(())
}

fn read_packet(file: &mut File, timeout: Duration) -> Result<Zeroizing<Vec<u8>>> {
    let deadline = Instant::now() + timeout;
    let pipe = HANDLE(file.as_raw_handle());
    wait_bytes(pipe, 4, timeout)?;
    let mut length = [0; 4];
    file.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length);
    ensure!(
        (1..=LIMIT as u32).contains(&length),
        "FaceID 消息长度无效。"
    );
    wait_bytes(
        pipe,
        length,
        deadline.saturating_duration_since(Instant::now()),
    )?;
    let mut data = Zeroizing::new(vec![0; length as usize]);
    file.read_exact(&mut data)?;
    Ok(data)
}

fn wait_bytes(pipe: HANDLE, count: u32, timeout: Duration) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut available = 0;
        unsafe {
            PeekNamedPipe(pipe, None, 0, None, Some(&mut available), None)?;
        }
        if available >= count {
            return Ok(());
        }
        ensure!(Instant::now() < deadline, "FaceID 服务通信超时。");
        thread::sleep(Duration::from_millis(20));
    }
}

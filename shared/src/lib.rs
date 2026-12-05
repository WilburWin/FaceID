mod pipe;
mod profile;

pub use pipe::{call, Client, Server, ENROLL, REJECT, REMOVE, SCAN, SETTINGS, STATUS, SYSTEM_SID};
pub use profile::{
    decode_password, encode_password, profile_owner, Enrollment, Profile, Template, TEMPLATES,
};

use anyhow::{bail, ensure, Result};
use std::{
    mem::size_of,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
};
use windows::{
    core::{w, PCWSTR, PWSTR},
    Win32::{
        Foundation::{LocalFree, HANDLE, HLOCAL},
        Security::{
            Authorization::ConvertSidToStringSidW, GetTokenInformation, LogonUserW,
            LookupAccountNameW, TokenUser, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT,
            PSID, SID_NAME_USE, TOKEN_USER,
        },
        System::{
            RemoteDesktop::{
                ProcessIdToSessionId, WTSFreeMemory, WTSGetActiveConsoleSessionId,
                WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
                WTS_CURRENT_SERVER_HANDLE, WTS_SESSIONSTATE_LOCK,
            },
            Threading::GetCurrentProcessId,
            WindowsProgramming::GetComputerNameW,
        },
    },
};
use zeroize::Zeroizing;

pub const PASSWORD_CAPACITY: usize = 256;
pub type Password = Zeroizing<[u16; PASSWORD_CAPACITY]>;

/// 只在系统托管的本机物理控制台选择账户，避免远程会话和切换用户。
pub fn console_session() -> Result<u32> {
    let mut session = 0;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
    ensure!(
        session == unsafe { WTSGetActiveConsoleSessionId() },
        "not the active console session"
    );
    Ok(session)
}

#[derive(Debug)]
pub struct Account {
    pub computer: String,
    pub name: String,
    pub locked: bool,
}

pub fn account(session: u32) -> Result<Account> {
    station(session)?.ok_or_else(|| anyhow::anyhow!("no signed-in account"))
}

/// 登录前 WTS 返回空用户名。查询失败时保留错误，不能按登录前处理。
pub fn station(session: u32) -> Result<Option<Account>> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0;
    let info = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            session,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )?;
        let info = (bytes as usize >= size_of::<WTSINFOEXW>() && !buffer.is_null())
            .then(|| buffer.0.cast::<WTSINFOEXW>().read_unaligned());
        WTSFreeMemory(buffer.0.cast());
        info
    };
    let Some(info) = info.filter(|info| info.Level == 1) else {
        bail!("Windows did not return console session information");
    };
    let info = unsafe { info.Data.WTSInfoExLevel1 };
    let name = read_wide(&info.UserName)?;
    if name.is_empty() {
        return Ok(None);
    }
    let computer = computer_name()?;
    let domain = read_wide(&info.DomainName)?;
    ensure!(
        domain.eq_ignore_ascii_case(&computer),
        "FaceID requires a signed-in local Windows account"
    );
    Ok(Some(Account {
        computer,
        name,
        locked: info.SessionFlags as u32 == WTS_SESSIONSTATE_LOCK,
    }))
}

pub fn computer_name() -> Result<String> {
    let mut computer = [0; 16];
    let mut len = computer.len() as u32;
    unsafe { GetComputerNameW(PWSTR(computer.as_mut_ptr()), &mut len)? };
    Ok(String::from_utf16(&computer[..len as usize])?)
}

pub fn active_console(session: u32) -> bool {
    session != u32::MAX && session == unsafe { WTSGetActiveConsoleSessionId() }
}

pub fn sign_in_allowed(session: u32, name: &str, boot: bool) -> bool {
    active_console(session)
        && station(session).is_ok_and(|user| match user {
            Some(user) => user.locked && user.name.eq_ignore_ascii_case(name),
            None => boot,
        })
}

pub fn local_user_sid(user: &Account) -> Result<String> {
    let name = wide(&format!("{}\\{}", user.computer, user.name));
    let (mut size, mut chars) = (0, 0);
    let mut use_type = SID_NAME_USE::default();
    unsafe {
        let _ = LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            PSID::default(),
            &mut size,
            PWSTR::null(),
            &mut chars,
            &mut use_type,
        );
        ensure!(
            (1..=1024).contains(&size) && (1..=256).contains(&chars),
            "无法查询本地账户。"
        );
        let mut sid = vec![0u32; (size as usize).div_ceil(4)];
        let mut domain = vec![0u16; chars as usize];
        let sid_ptr = PSID(sid.as_mut_ptr().cast());
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name.as_ptr()),
            sid_ptr,
            &mut size,
            PWSTR(domain.as_mut_ptr()),
            &mut chars,
            &mut use_type,
        )?;
        sid_text(sid_ptr)
    }
}

fn read_wide(value: &[u16]) -> Result<String> {
    let len = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    Ok(String::from_utf16(&value[..len])?)
}

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub fn verify_password(account: &Account, password: &Password, expected_sid: &str) -> Result<()> {
    let mut token = HANDLE::default();
    unsafe {
        LogonUserW(
            PCWSTR(wide(&account.name).as_ptr()),
            w!("."),
            PCWSTR(password.as_ptr()),
            LOGON32_LOGON_INTERACTIVE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )?;
    }
    let token = unsafe { OwnedHandle::from_raw_handle(token.0) };
    let sid = token_sid(HANDLE(token.as_raw_handle()))?;
    ensure!(
        sid == expected_sid,
        "password must belong to the current Windows user"
    );
    Ok(())
}

fn token_sid(token: HANDLE) -> Result<String> {
    let mut size = 0;
    unsafe {
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut size);
    }
    ensure!(
        size as usize >= size_of::<TOKEN_USER>(),
        "Windows did not return a user SID"
    );
    // TOKEN_USER 内含指针，用按指针对齐的缓冲区接收。
    let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(storage.as_mut_ptr().cast()),
            size,
            &mut size,
        )?;
        sid_text((*storage.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

unsafe fn sid_text(value: PSID) -> Result<String> {
    let mut sid = PWSTR::null();
    ConvertSidToStringSidW(value, &mut sid)?;
    let string = sid.to_string();
    let _ = LocalFree(HLOCAL(sid.0.cast()));
    Ok(string?)
}

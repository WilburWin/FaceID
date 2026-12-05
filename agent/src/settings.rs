use anyhow::{bail, ensure, Context, Result};
use faceid_shared::{call, wide, REMOVE, SETTINGS, STATUS};
use std::{os::windows::ffi::OsStrExt, path::PathBuf, time::Duration};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        System::{Registry::*, SystemInformation::GetSystemDirectoryW},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
    },
};

pub const DEFAULT_THRESHOLD: u8 = 50;
pub const MIN_THRESHOLD: u8 = 30;
pub const MAX_THRESHOLD: u8 = 95;
const TIMEOUT: Duration = Duration::from_secs(4);

pub fn enrollment() -> Result<Option<(u8, bool)>> {
    match &call(STATUS, &[], TIMEOUT)?[..] {
        [] => Ok(None),
        &[threshold, boot] => Ok(Some((threshold, boot != 0))),
        _ => bail!("FaceID 无法读取当前设置。"),
    }
}

pub fn save(threshold: u8, boot: bool) -> Result<()> {
    call(SETTINGS, &[threshold, u8::from(boot)], TIMEOUT)?;
    Ok(())
}

pub fn remove() -> Result<()> {
    call(REMOVE, &[], TIMEOUT)?;
    Ok(())
}

pub fn model_folder() -> Result<PathBuf> {
    Ok(install_value(w!("SystemPath"))?.into())
}

pub fn uninstall() -> Result<()> {
    let args = wide(&format!("/x {}", install_value(w!("ProductCode"))?));
    let installer = installer_exe()?;
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(installer.as_ptr()),
            PCWSTR(args.as_ptr()),
            None,
            SW_SHOWNORMAL,
        )
    };
    ensure!(result.0 as isize > 32, "无法启动 FaceID 卸载向导。");
    Ok(())
}

fn installer_exe() -> Result<Vec<u16>> {
    let mut system = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut system)) };
    ensure!(
        length != 0 && (length as usize) < system.len(),
        "无法找到 Windows Installer。"
    );
    let mut installer = PathBuf::from(String::from_utf16(&system[..length as usize])?);
    installer.push("msiexec.exe");
    Ok(installer.as_os_str().encode_wide().chain([0]).collect())
}

fn install_value(name: PCWSTR) -> Result<String> {
    let mut value = [0u16; 1024];
    let mut size = std::mem::size_of_val(&value) as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\FaceID"),
            name,
            RRF_RT_REG_SZ,
            None,
            Some(value.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .ok()
        .context("请从安装后的 FaceID 打开此功能。")?;
    }
    let length = value
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(value.len());
    Ok(String::from_utf16(&value[..length])?)
}

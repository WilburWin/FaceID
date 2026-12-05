use super::{allocate, task_string, Callback, Scan, CLSID, FIELDS};
use faceid_shared::{call, sign_in_allowed, wide, Account, Password, REJECT};
use std::{mem::size_of, ptr, sync::Arc, time::Duration};
use windows::{
    core::{implement, Result, PSTR, PWSTR},
    Win32::{
        Foundation::{
            BOOL, ERROR_INSUFFICIENT_BUFFER, E_FAIL, E_INVALIDARG, E_NOTIMPL, HANDLE, NTSTATUS,
        },
        Graphics::Gdi::HBITMAP,
        Security::{
            Authentication::Identity::{
                KerbInteractiveLogon, KerbWorkstationUnlockLogon, LsaConnectUntrusted,
                LsaDeregisterLogonProcess, LsaLookupAuthenticationPackage,
                KERB_INTERACTIVE_UNLOCK_LOGON, LSA_STRING, LSA_UNICODE_STRING,
            },
            Credentials::CredProtectW,
        },
        UI::Shell::*,
    },
};
use zeroize::Zeroizing;

// NTSTATUS 定义来自 Windows SDK 的 ntstatus.h。
const STATUS_LOGON_FAILURE: NTSTATUS = NTSTATUS(0xc000006du32 as i32);
const STATUS_WRONG_PASSWORD: NTSTATUS = NTSTATUS(0xc000006au32 as i32);

#[implement(ICredentialProviderCredential2)]
pub(super) struct Tile {
    pub session: u32,
    pub user: Account,
    pub sid: String,
    pub boot: bool,
    pub scenario: CREDENTIAL_PROVIDER_USAGE_SCENARIO,
    pub scan: Arc<Scan>,
    pub callback: Callback,
}

impl Tile {
    pub(super) fn retry(&self) {
        self.scan.start(&self.sid, &self.callback);
    }
}

impl ICredentialProviderCredential2_Impl for Tile_Impl {
    fn GetUserSid(&self) -> Result<PWSTR> {
        task_string(&self.sid)
    }
}

impl ICredentialProviderCredential_Impl for Tile_Impl {
    fn Advise(&self, _: Option<&ICredentialProviderCredentialEvents>) -> Result<()> {
        Ok(())
    }
    fn UnAdvise(&self) -> Result<()> {
        Ok(())
    }
    fn SetSelected(&self) -> Result<BOOL> {
        Ok(self.scan.ready().into())
    }
    fn SetDeselected(&self) -> Result<()> {
        Ok(())
    }

    fn GetFieldState(
        &self,
        field: u32,
        state: *mut CREDENTIAL_PROVIDER_FIELD_STATE,
        interactive: *mut CREDENTIAL_PROVIDER_FIELD_INTERACTIVE_STATE,
    ) -> Result<()> {
        if field as usize >= FIELDS.len() {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            state.write(CPFS_DISPLAY_IN_SELECTED_TILE);
            interactive.write(CPFIS_NONE);
        }
        Ok(())
    }

    fn GetStringValue(&self, field: u32) -> Result<PWSTR> {
        let &(text, _, _) = FIELDS.get(field as usize).ok_or(E_INVALIDARG)?;
        task_string(text)
    }

    fn GetBitmapValue(&self, _: u32) -> Result<HBITMAP> {
        Err(E_NOTIMPL.into())
    }
    fn GetCheckboxValue(&self, _: u32, _: *mut BOOL, _: *mut PWSTR) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetSubmitButtonValue(&self, _: u32) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }
    fn GetComboBoxValueCount(&self, _: u32, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn GetComboBoxValueAt(&self, _: u32, _: u32) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
    fn SetStringValue(&self, _: u32, _: &windows::core::PCWSTR) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetCheckboxValue(&self, _: u32, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn SetComboBoxSelectedValue(&self, _: u32, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
    fn CommandLinkClicked(&self, field: u32) -> Result<()> {
        if field != 1 {
            return Err(E_INVALIDARG.into());
        }
        self.retry();
        Ok(())
    }

    fn GetSerialization(
        &self,
        reply: *mut CREDENTIAL_PROVIDER_GET_SERIALIZATION_RESPONSE,
        serialization: *mut CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION,
        message: *mut PWSTR,
        icon: *mut CREDENTIAL_PROVIDER_STATUS_ICON,
    ) -> Result<()> {
        unsafe {
            reply.write(CPGSR_NO_CREDENTIAL_NOT_FINISHED);
            serialization.write(CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION::default());
            message.write(PWSTR::null());
            icon.write(CPSI_NONE);
        }
        let Some(password) = self.scan.take() else {
            return Ok(());
        };
        if !sign_in_allowed(self.session, &self.user.name, self.boot) {
            return Ok(());
        }
        let buffer = serialize(&self.user, self.scenario, &password)?;
        unsafe {
            serialization.write(buffer);
            reply.write(CPGSR_RETURN_CREDENTIAL_FINISHED);
        }
        Ok(())
    }

    fn ReportResult(
        &self,
        status: NTSTATUS,
        _: NTSTATUS,
        message: *mut PWSTR,
        icon: *mut CREDENTIAL_PROVIDER_STATUS_ICON,
    ) -> Result<()> {
        unsafe {
            message.write(PWSTR::null());
            icon.write(CPSI_NONE);
        }
        if matches!(status, STATUS_LOGON_FAILURE | STATUS_WRONG_PASSWORD) {
            let sid = self.sid.clone();
            let _ = std::thread::Builder::new()
                .name("FaceID rejection".into())
                .spawn(move || {
                    let _ = call(REJECT, sid.as_bytes(), Duration::from_secs(2));
                });
        }
        Ok(())
    }
}

fn serialize(
    user: &Account,
    scenario: CREDENTIAL_PROVIDER_USAGE_SCENARIO,
    password: &Password,
) -> Result<CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION> {
    let package = negotiate_package()?;
    let protected = protect(password)?;
    let computer = wide(&user.computer);
    let username = wide(&user.name);
    let mut logon = KERB_INTERACTIVE_UNLOCK_LOGON::default();
    logon.Logon.MessageType = if scenario == CPUS_UNLOCK_WORKSTATION {
        KerbWorkstationUnlockLogon
    } else {
        KerbInteractiveLogon
    };
    let fields = [
        (
            &mut logon.Logon.LogonDomainName,
            &computer[..computer.len() - 1],
        ),
        (&mut logon.Logon.UserName, &username[..username.len() - 1]),
        (&mut logon.Logon.Password, &protected[..protected.len() - 1]),
    ];
    // 登录结构内的字符串字段是相对于缓冲区开头的偏移，由 LSA 解析。
    let mut offset = size_of::<KERB_INTERACTIVE_UNLOCK_LOGON>();
    let total = offset
        + fields
            .iter()
            .map(|(_, value)| std::mem::size_of_val(*value))
            .sum::<usize>();
    unsafe {
        let buffer = allocate::<u8>(total)?;
        for (field, value) in fields {
            let bytes = std::mem::size_of_val(value);
            *field = LSA_UNICODE_STRING {
                Length: bytes as u16,
                MaximumLength: bytes as u16,
                Buffer: PWSTR(ptr::without_provenance_mut(offset)),
            };
            ptr::copy_nonoverlapping(value.as_ptr().cast::<u8>(), buffer.add(offset), bytes);
            offset += bytes;
        }
        buffer.cast::<KERB_INTERACTIVE_UNLOCK_LOGON>().write(logon);
        Ok(CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION {
            ulAuthenticationPackage: package,
            clsidCredentialProvider: CLSID,
            cbSerialization: total as u32,
            rgbSerialization: buffer,
        })
    }
}

fn protect(password: &Password) -> Result<Zeroizing<Vec<u16>>> {
    let length = password.iter().position(|&unit| unit == 0).ok_or(E_FAIL)? + 1;
    let mut size = 0;
    let error = unsafe { CredProtectW(false, &password[..length], PWSTR::null(), &mut size, None) }
        .err()
        .ok_or(E_FAIL)?;
    if error.code() != ERROR_INSUFFICIENT_BUFFER.to_hresult() || size == 0 {
        return Err(error);
    }
    let mut output = Zeroizing::new(vec![0; size as usize]);
    unsafe {
        CredProtectW(
            false,
            &password[..length],
            PWSTR(output.as_mut_ptr()),
            &mut size,
            None,
        )?
    };
    // 缓冲区大小含结尾的 NUL，打包时按 UNICODE_STRING 的约定去掉。
    Ok(output)
}

fn negotiate_package() -> Result<u32> {
    let mut handle = HANDLE::default();
    let mut id = 0;
    let mut name = *b"Negotiate\0";
    let name = LSA_STRING {
        Length: 9,
        MaximumLength: 10,
        Buffer: PSTR(name.as_mut_ptr()),
    };
    unsafe {
        LsaConnectUntrusted(&mut handle).ok()?;
        let status = LsaLookupAuthenticationPackage(handle, &name, &mut id);
        let _ = LsaDeregisterLogonProcess(handle);
        status.ok()?;
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::CoTaskMemFree;

    #[test]
    fn serializes_the_two_windows_scenarios() -> Result<()> {
        let user = Account {
            computer: "LOCAL".into(),
            name: "sample".into(),
            locked: true,
        };
        let mut password = Password::new([0; faceid_shared::PASSWORD_CAPACITY]);
        password[..4].copy_from_slice(&[116, 101, 115, 116]);
        for (scenario, expected) in [
            (CPUS_LOGON, KerbInteractiveLogon),
            (CPUS_UNLOCK_WORKSTATION, KerbWorkstationUnlockLogon),
        ] {
            let item = serialize(&user, scenario, &password)?;
            unsafe {
                let logon = item
                    .rgbSerialization
                    .cast::<KERB_INTERACTIVE_UNLOCK_LOGON>()
                    .read()
                    .Logon;
                CoTaskMemFree(Some(item.rgbSerialization.cast()));
                assert_eq!(logon.MessageType, expected);
                assert_eq!(
                    logon.LogonDomainName.Buffer.0.addr(),
                    size_of::<KERB_INTERACTIVE_UNLOCK_LOGON>()
                );
                assert!(logon.Password.Length > 8);
                assert_eq!(
                    logon.Password.Buffer.0.addr() + usize::from(logon.Password.Length),
                    item.cbSerialization as usize
                );
            }
        }
        Ok(())
    }
}

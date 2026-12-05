#![allow(non_snake_case)]

mod credential;

use credential::Tile;
use faceid_shared::{
    call, computer_name, console_session, decode_password, profile_owner, sign_in_allowed, wide,
    Account, SCAN,
};
use std::{
    cell::RefCell,
    ffi::c_void,
    mem::size_of,
    ptr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{implement, IUnknown, Interface, Result, GUID, HRESULT, PWSTR},
    Win32::{
        Foundation::{
            BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL,
            E_OUTOFMEMORY, E_POINTER, S_FALSE,
        },
        Storage::EnhancedStorage::PKEY_Identity_QualifiedUserName,
        System::Com::{
            CoInitializeEx, CoTaskMemAlloc, CoTaskMemFree, CoUninitialize, IClassFactory,
            IClassFactory_Impl, COINIT_MULTITHREADED,
        },
        UI::Shell::*,
    },
};
use windows_core::AgileReference;

const CLSID: GUID = GUID::from_u128(0x660e9c58_46f1_45d2_9cd6_10c50ac0dc7a);
const FIELDS: [(&str, CREDENTIAL_PROVIDER_FIELD_TYPE, GUID); 2] = [
    ("FaceID", CPFT_SMALL_TEXT, CPFG_CREDENTIAL_PROVIDER_LABEL),
    ("重新识别", CPFT_COMMAND_LINK, GUID::zeroed()),
];

type Ticket = (Instant, faceid_shared::Password);
type Callback = (AgileReference<ICredentialProviderEvents>, usize);

#[derive(Default)]
struct Scan {
    cancelled: AtomicBool,
    busy: AtomicBool,
    ticket: Mutex<Option<Ticket>>,
}

impl Scan {
    fn ready(&self) -> bool {
        let Ok(mut ticket) = self.ticket.lock() else {
            return false;
        };
        if ticket.as_ref().is_some_and(valid) {
            return true;
        }
        *ticket = None;
        false
    }

    fn take(&self) -> Option<faceid_shared::Password> {
        self.ticket
            .lock()
            .ok()?
            .take()
            .filter(valid)
            .map(|(_, password)| password)
    }

    fn start(self: &Arc<Self>, sid: &str, callback: &Callback) {
        if self.cancelled.load(Ordering::Acquire)
            || self.ready()
            || self.busy.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let scan = self.clone();
        let sid = sid.to_owned();
        let (events, context) = callback.clone();
        let worker = thread::Builder::new()
            .name("FaceID scan".into())
            .spawn(move || {
                scan.run(&sid, &events, context);
                scan.busy.store(false, Ordering::Release);
            });
        if worker.is_err() {
            self.busy.store(false, Ordering::Release);
        }
    }

    fn run(&self, sid: &str, events: &AgileReference<ICredentialProviderEvents>, context: usize) {
        // 管道等待和 COM 跨线程回调在工作线程完成，避免阻塞登录界面。
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return;
        }
        if let Ok(events) = events.resolve() {
            let password = call(SCAN, sid.as_bytes(), Duration::from_secs(14))
                .and_then(|data| decode_password(&data));
            if let (Ok(password), Ok(mut ticket)) = (password, self.ticket.lock()) {
                if !self.cancelled.load(Ordering::Acquire) {
                    *ticket = Some((Instant::now(), password));
                }
            }
            if !self.cancelled.load(Ordering::Acquire) && self.ready() {
                unsafe {
                    let _ = events.CredentialsChanged(context);
                }
            }
        }
        unsafe {
            CoUninitialize();
        }
    }
}

fn valid((issued, _): &Ticket) -> bool {
    issued.elapsed() < Duration::from_secs(4)
}

#[derive(Default)]
struct State {
    scenario: CREDENTIAL_PROVIDER_USAGE_SCENARIO,
    callback: Option<Callback>,
    users: Option<ICredentialProviderUserArray>,
    tile: Option<ICredentialProviderCredential>,
    scan: Arc<Scan>,
}

#[implement(ICredentialProvider, ICredentialProviderSetUserArray)]
#[derive(Default)]
struct Provider(RefCell<State>);

impl ICredentialProviderSetUserArray_Impl for Provider_Impl {
    fn SetUserArray(&self, users: Option<&ICredentialProviderUserArray>) -> Result<()> {
        self.0.borrow_mut().users = users.cloned();
        Ok(())
    }
}

impl ICredentialProvider_Impl for Provider_Impl {
    fn SetUsageScenario(&self, scenario: CREDENTIAL_PROVIDER_USAGE_SCENARIO, _: u32) -> Result<()> {
        if scenario != CPUS_LOGON && scenario != CPUS_UNLOCK_WORKSTATION {
            return Err(E_NOTIMPL.into());
        }
        self.0.borrow_mut().scenario = scenario;
        Ok(())
    }

    fn SetSerialization(
        &self,
        _: *const CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Advise(&self, events: Option<&ICredentialProviderEvents>, context: usize) -> Result<()> {
        let events = events.ok_or(E_POINTER)?;
        let mut state = self.0.borrow_mut();
        state.callback = Some((AgileReference::new(events)?, context));
        if state.tile.is_none() {
            state.attach();
        }
        Ok(())
    }

    fn UnAdvise(&self) -> Result<()> {
        let mut state = self.0.borrow_mut();
        state.scan.cancelled.store(true, Ordering::Release);
        state.scan.take();
        state.scan = Arc::default();
        state.callback = None;
        state.tile = None;
        Ok(())
    }

    fn GetFieldDescriptorCount(&self) -> Result<u32> {
        Ok(FIELDS.len() as u32)
    }

    fn GetFieldDescriptorAt(
        &self,
        index: u32,
    ) -> Result<*mut CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR> {
        let &(text, field_type, guid) = FIELDS.get(index as usize).ok_or(E_INVALIDARG)?;
        unsafe {
            let desc = allocate::<CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR>(1)?;
            let label = match task_string(text) {
                Ok(label) => label,
                Err(error) => {
                    CoTaskMemFree(Some(desc.cast()));
                    return Err(error);
                }
            };
            desc.write(CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR {
                dwFieldID: index,
                cpft: field_type,
                pszLabel: label,
                guidFieldType: guid,
            });
            Ok(desc)
        }
    }

    fn GetCredentialCount(
        &self,
        count: *mut u32,
        default: *mut u32,
        auto: *mut BOOL,
    ) -> Result<()> {
        let mut state = self.0.borrow_mut();
        if state.tile.is_none() {
            state.attach();
        }
        let ready = state.scan.ready();
        unsafe {
            count.write(u32::from(state.tile.is_some()));
            default.write(if ready {
                0
            } else {
                CREDENTIAL_PROVIDER_NO_DEFAULT
            });
            auto.write(ready.into());
        }
        Ok(())
    }

    fn GetCredentialAt(&self, index: u32) -> Result<ICredentialProviderCredential> {
        if index != 0 {
            return Err(E_INVALIDARG.into());
        }
        self.0
            .borrow()
            .tile
            .clone()
            .ok_or_else(|| E_INVALIDARG.into())
    }
}

impl State {
    fn attach(&mut self) {
        if self.scenario != CPUS_LOGON && self.scenario != CPUS_UNLOCK_WORKSTATION {
            return;
        }
        let (Some(users), Some(callback)) = (&self.users, &self.callback) else {
            return;
        };
        let Ok(session) = console_session() else {
            return;
        };
        let Ok(Some((sid, boot))) = profile_owner() else {
            return;
        };
        let Some(user) = find_user(users, &sid) else {
            return;
        };
        if !sign_in_allowed(session, &user.name, boot) {
            return;
        }
        let tile = Tile {
            session,
            user,
            sid,
            boot,
            scenario: self.scenario,
            scan: self.scan.clone(),
            callback: callback.clone(),
        };
        tile.retry();
        let tile: ICredentialProviderCredential2 = tile.into();
        self.tile = tile.cast().ok();
    }
}

fn find_user(users: &ICredentialProviderUserArray, sid: &str) -> Option<Account> {
    let computer = computer_name().ok()?;
    unsafe {
        (0..users.GetCount().ok()?).find_map(|index| {
            let user = users.GetAt(index).ok()?;
            if owned_string(user.GetSid().ok()?)? != sid {
                return None;
            }
            let full_name =
                owned_string(user.GetStringValue(&PKEY_Identity_QualifiedUserName).ok()?)?;
            let (domain, name) = full_name.split_once('\\')?;
            if !domain.eq_ignore_ascii_case(&computer) {
                return None;
            }
            Some(Account {
                computer: computer.clone(),
                name: name.to_owned(),
                locked: true,
            })
        })
    }
}

unsafe fn owned_string(value: PWSTR) -> Option<String> {
    if value.is_null() {
        return None;
    }
    let text = value.to_string().ok();
    CoTaskMemFree(Some(value.0.cast()));
    text
}

unsafe fn allocate<T>(count: usize) -> Result<*mut T> {
    let pointer = CoTaskMemAlloc(count * size_of::<T>()).cast::<T>();
    if pointer.is_null() {
        Err(E_OUTOFMEMORY.into())
    } else {
        Ok(pointer)
    }
}

fn task_string(text: &str) -> Result<PWSTR> {
    let data = wide(text);
    unsafe {
        let pointer = allocate(data.len())?;
        ptr::copy_nonoverlapping(data.as_ptr(), pointer, data.len());
        Ok(PWSTR(pointer))
    }
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Option<&IUnknown>,
        iid: *const GUID,
        result: *mut *mut c_void,
    ) -> Result<()> {
        if result.is_null() || iid.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            result.write(ptr::null_mut());
        }
        if outer.is_some() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }
        let provider: ICredentialProvider = Provider::default().into();
        unsafe { provider.query(iid, result).ok() }
    }

    fn LockServer(&self, _: BOOL) -> Result<()> {
        Ok(())
    }
}

#[no_mangle]
unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    iid: *const GUID,
    result: *mut *mut c_void,
) -> HRESULT {
    if result.is_null() || class.is_null() || iid.is_null() {
        return E_POINTER;
    }
    result.write(ptr::null_mut());
    if *class != CLSID {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory: IClassFactory = Factory.into();
    factory.query(iid, result)
}

#[no_mangle]
extern "system" fn DllCanUnloadNow() -> HRESULT {
    // 识别回调可能比 COM 对象活得更久，保持 DLL 加载到 LogonUI 退出。
    S_FALSE
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_creates_v2_provider_without_registering() -> Result<()> {
        unsafe {
            let mut raw = ptr::null_mut();
            DllGetClassObject(&CLSID, &IClassFactory::IID, &mut raw).ok()?;
            let factory = IClassFactory::from_raw(raw);
            let provider: ICredentialProvider = factory.CreateInstance(None)?;
            provider.cast::<ICredentialProviderSetUserArray>()?;
            provider.SetUsageScenario(CPUS_LOGON, 0)?;
            provider.SetUsageScenario(CPUS_UNLOCK_WORKSTATION, 0)?;
            assert_eq!(
                provider
                    .SetUsageScenario(CPUS_CREDUI, 0)
                    .unwrap_err()
                    .code(),
                E_NOTIMPL
            );
            assert_eq!(provider.GetFieldDescriptorCount()?, FIELDS.len() as u32);
        }
        Ok(())
    }
}

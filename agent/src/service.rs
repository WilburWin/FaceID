use crate::{camera::MediaFoundation, vision::Vision, worker};
use anyhow::{bail, ensure, Context, Result};
use faceid_shared::{
    account, encode_password, sign_in_allowed, verify_password, Client, Enrollment, Profile,
    Server, ENROLL, REJECT, REMOVE, SCAN, SETTINGS, STATUS, SYSTEM_SID,
};
use std::{
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{w, PWSTR},
    Win32::{
        Foundation::ERROR_CALL_NOT_IMPLEMENTED,
        System::{
            LibraryLoader::{
                SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_APPLICATION_DIR,
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            },
            Services::*,
        },
    },
};
use zeroize::Zeroizing;

const NAME: windows::core::PCWSTR = w!("FaceIDService");
static STOP: AtomicBool = AtomicBool::new(false);

pub fn dispatch() -> Result<()> {
    unsafe {
        SetDefaultDllDirectories(
            LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
        )?;
        StartServiceCtrlDispatcherW(
            [
                SERVICE_TABLE_ENTRYW {
                    lpServiceName: PWSTR(NAME.0.cast_mut()),
                    lpServiceProc: Some(start),
                },
                SERVICE_TABLE_ENTRYW::default(),
            ]
            .as_ptr(),
        )?;
    }
    Ok(())
}

unsafe extern "system" fn start(_: u32, _: *mut PWSTR) {
    let Ok(status) = (unsafe { RegisterServiceCtrlHandlerExW(NAME, Some(control), None) }) else {
        return;
    };
    let result = run(status);
    let exit_code = result.err().map_or(0, |error| {
        error
            .downcast_ref::<windows::core::Error>()
            .map_or(1, |source| source.code().0 as u32)
    });
    let _ = report(status, SERVICE_STOPPED, exit_code);
}

unsafe extern "system" fn control(kind: u32, _: u32, _: *mut c_void, _: *mut c_void) -> u32 {
    match kind {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            STOP.store(true, Ordering::Release);
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => return ERROR_CALL_NOT_IMPLEMENTED.0,
    }
    0
}

fn report(
    handle: SERVICE_STATUS_HANDLE,
    state: SERVICE_STATUS_CURRENT_STATE,
    code: u32,
) -> Result<()> {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN
        } else {
            0
        },
        dwWin32ExitCode: if code == 0 { 0 } else { 1066 },
        dwServiceSpecificExitCode: code,
        ..Default::default()
    };
    unsafe {
        SetServiceStatus(handle, &status)?;
    }
    Ok(())
}

fn run(status: SERVICE_STATUS_HANDLE) -> Result<()> {
    // 密码落盘之前先锁定录入项。权限设置失败时服务退出。
    Profile::protect_store()?;
    let mut server = Server::new()?;
    let mut state = State::default();
    report(status, SERVICE_RUNNING, 0)?;
    while !STOP.load(Ordering::Acquire) {
        if server
            .serve(|client, command, data| state.handle(client, command, data))
            .is_err()
        {
            thread::sleep(Duration::from_millis(40));
        }
    }
    Ok(())
}

#[derive(Default)]
struct State {
    // 识别模型首次使用时加载。进程启动和设置操作不访问摄像头。
    vision: Option<Vision>,
    last_ticket: Option<(String, Instant)>,
}

impl State {
    fn handle(&mut self, client: Client, command: u8, data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let existing = Profile::load()?;
        if matches!(command, SCAN | REJECT) {
            ensure!(
                client.sid == SYSTEM_SID,
                "只有 Windows 登录界面可以请求识别。"
            );
            let profile = existing.context("FaceID 尚未录入。")?;
            ensure!(data == profile.sid.as_bytes(), "所选账户与录入账户不一致。");
            return self.sign_in(client.session, profile, command);
        }

        let user = account(client.session).context("请先登录本机 Windows 本地账户。")?;
        ensure!(
            !user.locked && client.sid != SYSTEM_SID,
            "请在已解锁的桌面更改设置。"
        );
        // 设置调用需要绑定当前桌面账户，不能由同一会话中的其他身份进程代办。
        ensure!(
            faceid_shared::local_user_sid(&user)? == client.sid,
            "请使用当前登录账户打开 FaceID。"
        );
        ensure!(
            existing
                .as_ref()
                .is_none_or(|profile| profile.sid == client.sid),
            "这台电脑已为另一个账户录入。请使用该账户停用后再录入。"
        );
        match command {
            STATUS => Ok(Zeroizing::new(existing.map_or_else(Vec::new, |profile| {
                vec![
                    profile.enrollment.threshold,
                    u8::from(profile.enrollment.boot),
                ]
            }))),
            ENROLL => {
                let enrollment = Enrollment::decode(data)?;
                verify_password(&user, &enrollment.password, &client.sid)
                    .context("密码验证失败。请输入 Windows 本地账户密码。")?;
                Profile {
                    sid: client.sid,
                    name: user.name,
                    enrollment,
                }
                .save()?;
                Profile::clear_camera_stats();
                self.last_ticket = None;
                Ok(Zeroizing::new(Vec::new()))
            }
            REMOVE => {
                Profile::remove()?;
                self.last_ticket = None;
                Ok(Zeroizing::new(Vec::new()))
            }
            SETTINGS => {
                let [threshold, boot] = data else {
                    bail!("设置数据无效。");
                };
                ensure!(
                    (30..=95).contains(threshold) && *boot <= 1,
                    "设置数据无效。"
                );
                if let Some(mut profile) = existing {
                    profile.enrollment.threshold = *threshold;
                    profile.enrollment.boot = *boot != 0;
                    profile.save()?;
                }
                Ok(Zeroizing::new(Vec::new()))
            }
            _ => bail!("FaceID 请求无效。"),
        }
    }

    fn sign_in(
        &mut self,
        session: u32,
        profile: Profile,
        command: u8,
    ) -> Result<Zeroizing<Vec<u8>>> {
        let enrollment = &profile.enrollment;
        if command == REJECT {
            if self.last_ticket.take().is_some_and(|(sid, issued)| {
                sid == profile.sid && issued.elapsed() < Duration::from_secs(10)
            }) {
                // 密码变化后停止自动提交，用户仍可用 Windows 登录并重新录入。
                Profile::remove()?;
            }
            return Ok(Zeroizing::new(Vec::new()));
        }
        ensure!(
            sign_in_allowed(session, &profile.name, enrollment.boot),
            "当前无法刷脸登录。"
        );
        let vision = match &mut self.vision {
            Some(vision) => vision,
            slot => {
                let mut folder = std::env::current_exe()?;
                folder.pop();
                slot.insert(Vision::new(&folder)?)
            }
        };
        let media = MediaFoundation::new()?;
        ensure!(
            worker::recognize(&media, vision, enrollment, &STOP)?,
            "未匹配到已录入的人脸。"
        );
        ensure!(
            sign_in_allowed(session, &profile.name, enrollment.boot),
            "Windows 登录状态已变化。"
        );
        self.last_ticket = Some((profile.sid, Instant::now()));
        Ok(Zeroizing::new(
            encode_password(&enrollment.password).to_vec(),
        ))
    }
}

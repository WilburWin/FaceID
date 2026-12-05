use std::time::Duration;

use anyhow::Result;
use faceid_shared::{call, SCAN, STATUS};

#[test]
#[ignore = "requires an installed FaceID service and a local Windows desktop"]
fn desktop_can_read_settings_but_cannot_request_a_credential() -> Result<()> {
    let timeout = Duration::from_secs(3);
    assert!(matches!(call(STATUS, &[], timeout)?.len(), 0 | 2));
    let error = call(SCAN, &[], timeout).unwrap_err();
    assert_eq!(error.to_string(), "只有 Windows 登录界面可以请求识别。");
    Ok(())
}

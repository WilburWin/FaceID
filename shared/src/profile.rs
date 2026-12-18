use super::{Password, PASSWORD_CAPACITY};
use anyhow::{ensure, Result};
use std::{slice, str};
use windows::{
    core::{w, PCWSTR},
    Win32::{
        Foundation::{LocalFree, ERROR_FILE_NOT_FOUND, HLOCAL},
        Security::{
            Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
            Cryptography::{
                CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
            },
            DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        },
        System::Registry::*,
    },
};
use zeroize::{Zeroize, Zeroizing};

const KEY: PCWSTR = w!(r"SOFTWARE\FaceID\Enrollment");
const VALUE: PCWSTR = w!("ProfileV1");
const CAMERA_STATS: PCWSTR = w!("CameraStatsV1");
const PASSWORD_BYTES: usize = PASSWORD_CAPACITY * 2;
pub const TEMPLATES: usize = 3;
pub type Template = [f32; 128];

pub struct Enrollment {
    pub password: Password,
    pub threshold: u8,
    pub boot: bool,
    pub camera: String,
    pub templates: Vec<Template>,
}

impl Enrollment {
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut data = Zeroizing::new(Vec::with_capacity(
            PASSWORD_BYTES + 3 + self.camera.len() + 1 + self.templates.len() * 512,
        ));
        data.extend_from_slice(&encode_password(&self.password)[..]);
        data.extend_from_slice(&[self.threshold, u8::from(self.boot)]);
        data.extend_from_slice(self.camera.as_bytes());
        data.push(0);
        for template in &self.templates {
            for value in template {
                data.extend_from_slice(&value.to_le_bytes());
            }
        }
        data
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let invalid = "录入数据无效。";
        ensure!(data.len() >= PASSWORD_BYTES + 3, "{invalid}");
        let password = decode_password(&data[..PASSWORD_BYTES])?;
        let threshold = data[PASSWORD_BYTES];
        let boot = data[PASSWORD_BYTES + 1];
        ensure!((30..=95).contains(&threshold) && boot <= 1, "{invalid}");
        let (camera, raw_templates) = split_text(&data[PASSWORD_BYTES + 2..])?;
        ensure!(!camera.is_empty() && camera.len() <= 1024, "{invalid}");
        let (frames, remainder) = raw_templates.as_chunks::<512>();
        ensure!(
            (1..=TEMPLATES).contains(&frames.len()) && remainder.is_empty(),
            "{invalid}"
        );
        let mut templates = Vec::with_capacity(TEMPLATES);
        for frame in frames {
            let (components, _) = frame.as_chunks::<4>();
            let mut template = [0.0; 128];
            for (value, bytes) in template.iter_mut().zip(components) {
                *value = f32::from_le_bytes(*bytes);
            }
            let norm: f32 = template.iter().map(|x| x * x).sum();
            ensure!((0.99..=1.01).contains(&norm), "{invalid}");
            templates.push(template);
        }
        Ok(Self {
            password,
            threshold,
            boot: boot != 0,
            camera: camera.into(),
            templates,
        })
    }
}

pub fn encode_password(password: &Password) -> Zeroizing<[u8; PASSWORD_BYTES]> {
    let mut data = Zeroizing::new([0; PASSWORD_BYTES]);
    let (words, _) = data.as_chunks_mut::<2>();
    for (word, unit) in words.iter_mut().zip(password.iter()) {
        *word = unit.to_le_bytes();
    }
    data
}

pub fn decode_password(data: &[u8]) -> Result<Password> {
    ensure!(data.len() == PASSWORD_BYTES, "凭据长度无效。");
    let mut password = Password::new([0; PASSWORD_CAPACITY]);
    let (words, _) = data.as_chunks::<2>();
    for (unit, word) in password.iter_mut().zip(words) {
        *unit = u16::from_le_bytes(*word);
    }
    ensure!(
        password[0] != 0 && password[PASSWORD_CAPACITY - 1] == 0,
        "凭据无效。"
    );
    Ok(password)
}

pub struct Profile {
    pub sid: String,
    pub name: String,
    pub enrollment: Enrollment,
}

impl Profile {
    pub fn protect_store() -> Result<()> {
        let key = Key::open(KEY_SET_VALUE | REG_SAM_FLAGS(0x40000))?;
        unsafe {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;;KA;;;SY)(A;;KA;;;BA)"),
                1,
                &mut descriptor,
                None,
            )?;
            let result = RegSetKeySecurity(
                key.0,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                descriptor,
            );
            let _ = LocalFree(HLOCAL(descriptor.0));
            result.ok()?;
        }
        Ok(())
    }

    pub fn save(&self) -> Result<()> {
        let enrollment = self.enrollment.encode();
        let mut plaintext =
            Zeroizing::new(Vec::with_capacity(self.name.len() + 1 + enrollment.len()));
        plaintext.extend_from_slice(self.name.as_bytes());
        plaintext.push(0);
        plaintext.extend_from_slice(&enrollment);
        let ciphertext = dpapi(&plaintext, true)?;
        // SID 供凭据提供程序选 Windows 账户。整条记录通过单次注册表写入更新。
        let mut record = self.sid.as_bytes().to_vec();
        record.extend_from_slice(&[0, u8::from(self.enrollment.boot)]);
        record.extend_from_slice(&ciphertext);
        let key = Key::open(KEY_SET_VALUE)?;
        unsafe {
            RegSetValueExW(key.0, VALUE, 0, REG_BINARY, Some(&record)).ok()?;
        }
        Ok(())
    }

    pub fn load() -> Result<Option<Self>> {
        let Some(record) = read_record(VALUE)? else {
            return Ok(None);
        };
        let (sid, ciphertext) = split_text(&record)?;
        let plaintext = dpapi(ciphertext.get(1..).unwrap_or_default(), false)?;
        let (name, enrollment) = split_text(&plaintext)?;
        Ok(Some(Self {
            sid: sid.into(),
            name: name.into(),
            enrollment: Enrollment::decode(enrollment)?,
        }))
    }

    // 性能缓存与身份记录分别写入，读写失败时仍可正常使用摄像头。
    pub fn camera_stats() -> Option<Vec<u8>> {
        read_record(CAMERA_STATS).ok().flatten()
    }

    pub fn save_camera_stats(data: &[u8]) {
        if let Ok(key) = Key::open(KEY_SET_VALUE) {
            unsafe {
                let _ = RegSetValueExW(key.0, CAMERA_STATS, 0, REG_BINARY, Some(data));
            }
        }
    }

    pub fn clear_camera_stats() {
        if let Ok(key) = Key::open(KEY_SET_VALUE) {
            unsafe {
                let _ = RegDeleteValueW(key.0, CAMERA_STATS);
            }
        }
    }

    pub fn remove() -> Result<()> {
        let key = Key::open(KEY_SET_VALUE)?;
        Self::clear_camera_stats();
        let result = unsafe { RegDeleteValueW(key.0, VALUE) };
        if result != ERROR_FILE_NOT_FOUND {
            result.ok()?;
        }
        Ok(())
    }
}

pub fn profile_owner() -> Result<Option<(String, bool)>> {
    read_record(VALUE)?
        .map(|record| {
            let (sid, data) = split_text(&record)?;
            Ok((sid.to_owned(), data.first() == Some(&1)))
        })
        .transpose()
}

struct Key(HKEY);

impl Key {
    fn open(access: REG_SAM_FLAGS) -> Result<Self> {
        let mut key = HKEY::default();
        unsafe {
            RegOpenKeyExW(HKEY_LOCAL_MACHINE, KEY, 0, access, &mut key).ok()?;
        }
        Ok(Self(key))
    }
}

impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn read_record(name: PCWSTR) -> Result<Option<Vec<u8>>> {
    let mut record = vec![0u8; 8192];
    let mut size = record.len() as u32;
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            KEY,
            name,
            RRF_RT_REG_BINARY,
            None,
            Some(record.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if result == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    result.ok()?;
    record.truncate(size as usize);
    Ok(Some(record))
}

fn split_text(data: &[u8]) -> Result<(&str, &[u8])> {
    let end = data
        .iter()
        .position(|&x| x == 0)
        .ok_or_else(|| anyhow::anyhow!("录入数据无效。"))?;
    Ok((str::from_utf8(&data[..end])?, &data[end + 1..]))
}

fn dpapi(input: &[u8], protect: bool) -> Result<Zeroizing<Vec<u8>>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: input.len() as u32,
        pbData: input.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // 使用服务账户的 DPAPI 用户作用域。交互用户无法解密这个记录。
    unsafe {
        if protect {
            CryptProtectData(
                &input,
                w!("FaceID"),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        } else {
            CryptUnprotectData(
                &input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )?;
        }
        let bytes = slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let data = Zeroizing::new(bytes.to_vec());
        bytes.zeroize();
        let _ = LocalFree(HLOCAL(output.pbData.cast()));
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_round_trips_and_rejects_a_truncated_template() -> Result<()> {
        let mut password = Password::new([0; PASSWORD_CAPACITY]);
        password[0] = u16::from(b'P');
        let mut template = [0.0; 128];
        template[0] = 1.0;
        let enrollment = Enrollment {
            password,
            threshold: 75,
            boot: true,
            camera: "sample-device".into(),
            templates: vec![template],
        };
        let data = enrollment.encode();
        let decoded = Enrollment::decode(&data)?;
        assert_eq!(*decoded.password, *enrollment.password);
        assert_eq!(decoded.threshold, enrollment.threshold);
        assert_eq!(decoded.boot, enrollment.boot);
        assert_eq!(decoded.camera, enrollment.camera);
        assert_eq!(decoded.templates, enrollment.templates);
        assert!(Enrollment::decode(&data[..data.len() - 1]).is_err());
        Ok(())
    }
}

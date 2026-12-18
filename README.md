<img src="agent/faceid.png" alt="FaceID 图标" width="80" align="right">

# FaceID

FaceID 是一款用 Rust 编写的 Windows 10 人脸登录工具。它使用普通 RGB 摄像头，在本机识别人脸，适合个人电脑上重视便利性的场景。

## 下载和安装

1. 从 [GitHub Releases](../../releases) 获取已发布的安装包，或从源码构建。
2. 双击 MSI，按安装向导操作。安装需要管理员权限，桌面程序的目录可以在向导中更改。安装后，桌面和开始菜单会出现 FaceID 快捷方式。
3. 使用有密码的 Windows 10 x64 本地账户打开 FaceID。选择摄像头，然后打开实时预览并抓拍，或导入一张清晰的 JPEG 或 PNG 正面照。也可以直接看向摄像头，在启用时现场录入。
4. 输入一次 Windows 本地账户密码，勾选「重启后刷脸登录」，点击「启用人脸解锁」。
5. 点击「锁屏试用」，唤出登录界面并正视摄像头。自动识别超时后，可在「登录选项」中选择 FaceID 并点击「重新识别」，或使用 Windows 密码或 PIN。

0.4.0 开发版加入了登录前识别流程，已在 Windows 10 上验证安装和服务启动。重启刷脸仍待现场验证。单机可录入一个本地账户。使用 Microsoft 账户、域账户或远程桌面的设备需要使用各自原有的登录方式。

## 使用和设置

- **重启后刷脸登录**默认勾选。录入后，开机启动的 Windows 服务响应登录界面的识别请求，FaceID 设置窗口可以关闭。取消勾选后，仍可在已登录账户锁屏时刷脸。
- **自动提速**在刷脸时学习当前摄像头的启动和处理耗时。有两种合适的格式时，前四次成功识别交替试用，之后优先用耗时较短的格式，每累计 16 次成功识别再复测另一种。仅有一种格式时会记住它，减少重复枚举。备选格式超时后，下一轮会回到高清模式。预览和抓拍始终优先使用高清模式。学习记录只包含设备与格式指纹、格式编号、计数、回退标记和耗时，重启后继续使用。重新录入或停用会清除学习记录。
- **识别阈值**可在 0.30–0.95 之间调整，默认 0.50。数值越高，匹配越严格，也更容易拒绝本人。请在实际光线下测试口罩、眼镜等情况。
- **停用**会清除本机录入记录。更改 Windows 密码或更换摄像头后，请重新录入。如果从 0.3.1 升级，需要在新版完成一次录入。
- **卸载**可从开始菜单打开「卸载 FaceID」，也可使用 Windows 的「应用和功能」。卸载程序会移除服务、登录组件、快捷方式和录入设置。如果 Windows 提示重新启动，请按提示完成。

## 数据和安全

摄像头画面和参考照片在本机处理。服务把人脸特征和首次录入提供的 Windows 账户密码通过 Windows DPAPI 加密，并存放于仅系统和管理员可访问的注册表项。识别成功后，Windows Credential Provider 提交凭据，由 Windows 完成登录验证。

普通 RGB 摄像头缺少活体检测。照片或屏幕回放可能通过，提高阈值也无法保证拦截。Windows 原有的密码和 PIN 登录入口可用于恢复访问。

## 从源码构建

开发环境需要 Rust 的 `x86_64-pc-windows-msvc` 工具链、MSVC 和 Windows SDK。在项目目录运行以下命令。

```powershell
powershell.exe -NoProfile -ExecutionPolicy RemoteSigned -File .\build.ps1
```

脚本会下载并校验模型、ONNX Runtime 和 WiX，生成 `dist/FaceID-Setup-0.4.1-x64.msi`。使用安装包时，双击 MSI 即可。

| 目录 | 用途 |
| --- | --- |
| `agent` | 设置窗口、Media Foundation 摄像头预览、识别和 Windows 后台服务 |
| `provider` | Windows Credential Provider V2 |
| `shared` | 本地账户验证、命名管道、录入存储 |
| `installer` | MSI 安装和卸载 |

人脸检测和匹配使用 [YuNet](https://github.com/opencv/opencv_zoo/tree/main/models/face_detection_yunet) 与 [SFace](https://github.com/opencv/opencv_zoo/tree/main/models/face_recognition_sface)，由 [ONNX Runtime](https://github.com/microsoft/onnxruntime) 在本机运行。安装目录的 `licenses` 文件夹保留这些组件各自的许可证和第三方声明。

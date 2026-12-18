# dsh-agent-host

Windows 桌面版的独立 Rust 宿主。Flutter 负责窗口和交互，宿主持有托盘、网关、手机连接和 Agent 进程。两者生命周期分离（Split-Lifetime）。宿主接管托盘后，关窗会退出 Flutter，托盘可重新打开窗口并复用原连接。主动停止宿主后，自动重连不会把它拉起。

## 构建与测试

在本目录使用稳定版 Rust（MSVC 工具链）和 Windows SDK。构建宿主无需 Flutter 或 Node。

```powershell
cargo build --release -p dsh-agent-host
cargo test --workspace
```

产物为 `target/release/dsh-agent-host.exe`，Windows x64 单文件约 5.5 MiB，已嵌入 `assets/icons/app_icon.ico`。

完整测试需要 PATH 中的 Node.js（已验证 26）和 Git。协议测试读取 `fixtures/`、仓内 `../tests/fixtures/gateway/` 与 `../agent-host/lib/`，并用 `git show` 对照 v2.1.0 原版模块。请使用含 `605d8742` 的完整克隆。

## 工作区

| `crates/` 下的包 | 职责 |
| --- | --- |
| `dsh-agent-host` | 命令行、守护进程、启动与停机 |
| `dsh-agents` | Agent 进程、会话、HTTP 与 WebSocket 服务 |
| `dsh-protocol` | 配对、Noise、网关与蜂巢同步 |
| `dsh-storage` | 本地数据存储与迁移 |
| `dsh-os` | Windows 托盘、进程管理与自启 |
| `dsh-types` | 共享类型、标识与序列化 |

从仓库根目录运行 `pwsh -File tooling/build-desktop-rust-host.ps1` 可编译 Flutter 和宿主并打包。解压后运行 `dsh_go.exe`。详见[桌面接入与验证](../../docs/design/desktop-rust-host.md)。

# 桌面版：Flutter 前台与独立 Rust 宿主

[桌面版](desktop.md)的页面、网关和设备配对入口不变。Flutter 负责窗口和交互，独立的 `dsh-agent-host` 持有网关、手机连接和 Agent；关窗不向宿主发送停止请求。

## 启动与关窗

- `LocalHost` 依次查找有效的 `DSH_GO_RUST_HOST`、程序目录下的 `data/host/dsh-agent-host.exe`（Unix 无 `.exe`）。两者都不存在才沿用 Node 的安装、更新和启动流程。选中 Rust 后不查找 Node、不加载 JS 宿主包；启动失败直接报错。
- 在数据目录读取 `host.json`，用认证的回环连接探活。冷启动和重连均通过 `POST /dsh-go/v1/host` 的 `register-ui` 登记 UI 路径和本地化菜单；兼容只支持 `agent-host` 探活的旧 Node。冷启动运行 `start --json [--data <目录>] --tray --launch-ui <UI 路径>`，用返回的端口和认证信息连接，再以 `GET /dsh-go/v1/host` 确认托盘归属。Windows 后台进程不得继承启动器的标准流管道，否则 Flutter 收不到输出结束信号。
- 有 Rust 程序时推迟创建 Flutter 托盘。仅当 `engine=rust` 且 `trayOwned=true` 时由宿主独占托盘。启用“关闭时收进系统托盘”时，点 × 立即隐藏窗口，保存窗口位置、尺寸和最大化状态，等待聊天文字草稿写入，再销毁窗口并退出 Flutter 进程。托盘重新打开 UI 后复用宿主。旧 Node 或宿主未取得托盘时，仍由 Flutter 建托盘，开启“关闭时收进系统托盘”则隐藏窗口。
- 托盘退出或 `stop` 在断开网关前写入数据目录的 `stopped.json`，自动重连不启动已主动停机的宿主；重新打开或手动重试会清除标记。异常断线和计划重启不写标记。`start --reconnect` 让宿主在获取单实例锁后再次检查停机标记。
- `register-ui` 只接受存在的本地绝对可执行路径。Rust 拒绝注册时不认领托盘；仅旧 Node 的 404/405/501 可忽略。窗口状态、草稿保存和窗口销毁各最多等待两秒。明确退出、关闭收进托盘选项后关窗或安装更新仍走 `stopForQuit`。安装器在覆盖或卸载前精确匹配宿主路径，按各进程的 `--data`（如有）和 `--expect-exe` 定向停机。

## Windows 构建、联调与打包

[宿主源码](../../runtime/agent-host-rust/README.md)在本仓 `runtime/agent-host-rust/`。从仓库根目录运行以下命令，需要 PowerShell 7、Rust MSVC、Windows SDK 和通过 `flutter doctor` 检查的 Visual Studio C++ 桌面开发环境。

```powershell
pwsh -File tooling/build-desktop-rust-host.ps1
```

默认从 `app/pubspec.yaml` 读取版本并用 `tooling/build_number.py` 生成构建号；可传 `-BuildName`、`-BuildNumber`。`DSH_APP_VERSION` 默认取 `版本+构建号`，也可由同名环境变量指定。脚本用 `Cargo.lock` 编译宿主，再构建 Flutter Windows Release，写入 `dist/`。解压后运行 `dsh_go.exe`，它会找到 `data/host/dsh-agent-host.exe`。可用 `-RustHostExe` 指定预编译宿主，或用 `-FromFlutterDir` 指定已有的 Flutter Release 目录（直接包含 `dsh_go.exe`）。`-Out` 可改输出目录。

单独验证时，基线为 `v2.1.2`（`f5fd6e51f`）；完整 Rust 测试还需要 Node.js。以下命令从仓库根目录开始执行。

```powershell
cd runtime/agent-host-rust
cargo build --release -p dsh-agent-host
cargo test --workspace
cd ../../app
flutter pub get
flutter test --no-pub test/desktop/rust_host_integration_test.dart test/desktop/rust_host_lifecycle_test.dart
cd ..
pwsh -File tooling/test-desktop-rust-host.ps1
```

两种测试默认使用 `runtime/agent-host-rust/target/release/dsh-agent-host.exe`，可通过 `DSH_TEST_RUST_HOST` 覆盖。Windows 生命周期测试会把宿主复制到临时目录，在隔离的数据目录中验证重启、崩溃重连和主动停机。未编译宿主时该用例会跳过。

默认输出 `dsh-go-windows-x64-2.1.2-rust-host.zip`，保留原目录，不打入 `data/node/`。重打包不会重编 `data/app.so` 或 Windows runner；未修改的官方 2.1.2 只能用于包体对照。零 Node 运行、关窗释放和双路径提权需要本分支构建的 Release。

## 防火墙

Rust 状态的 `executable` / `program` 必须与随包路径一致，字段冲突时拒绝放行。旧 Node 沿用 `host.json` 的 `program`。仅在用户同意后申请 UAC。普通进程与提权助手各自以自身目录为准，只允许 `data/host/dsh-agent-host.exe` 或 `data/node/node.exe`；拒绝路径穿越、重解析点及包外路径。规则限专用网络入站。环境变量能指定开发宿主，不能扩大提权范围。

#ifndef RUNNER_FIREWALL_ELEVATION_H_
#define RUNNER_FIREWALL_ELEVATION_H_

#include <windows.h>

#include <optional>
#include <string>
#include <vector>

namespace firewall {

// Windows Firewall rule name specified in docs/design/desktop.md ("DSH Go 主机").
inline constexpr wchar_t kRuleName[] = L"DSH Go \u4E3B\u673A";
inline constexpr wchar_t kHelperFlag[] = L"--dsh-allow-firewall";

// Exit codes returned by the elevated helper process (`dsh_go.exe --dsh-allow-firewall <host.exe>`).
inline constexpr int kHelperExitOk = 0;
inline constexpr int kHelperExitInvalidArgs = 2;
inline constexpr int kHelperExitNotFound = 3;
inline constexpr int kHelperExitSpawnFailed = 4;
inline constexpr int kHelperExitNetshFailed = 5;

struct PathValidation {
  bool ok = false;
  std::wstring normalized;
  std::string error_code;
  std::string error_message;
};

enum class ElevationStatus {
  kAllowed,
  kCancelled,
  kInvalidProgram,
  kNotFound,
  kFailed,
  kTimeout,
};

struct ElevationResult {
  ElevationStatus status = ElevationStatus::kFailed;
  std::string code;
  std::string message;
};

// Both caller and elevated helper use their own runner path as the trust root.
PathValidation ValidateHostProgramPath(const std::wstring& raw_path,
                                       const std::wstring& exe_path);

// Resolves `<dir of exe_path>\data\node\node.exe`.
std::wstring DefaultBundledNodePath(const std::wstring& exe_path);

// Quotes a single argument using Microsoft Win32 CommandLineToArgvW rules.
std::wstring QuoteWin32Arg(const std::wstring& arg);

// Builds parameters passed to `dsh_go.exe` via ShellExecuteExW("runas").
std::wstring BuildHelperParameters(const std::wstring& normalized_program);

// Builds the three idempotent netsh command lines run by the elevated helper:
//   1. delete all inbound rules for |normalized_program| (removes Windows auto-block rules)
//   2. delete any stale inbound rule named "DSH Go 主机" (removes old install-dir rules)
//   3. add inbound allow rule on profile=private for |normalized_program|
std::vector<std::wstring> BuildNetshCommandLines(
    const std::wstring& netsh_exe,
    const std::wstring& normalized_program);

// True if |path| exists on disk and is not a directory.
bool IsRegularFile(const std::wstring& path);

// If this process was launched with `--dsh-allow-firewall`, runs the elevated
// netsh sequence and returns the process exit code. Otherwise returns nullopt
// so normal GUI startup proceeds.
std::optional<int> MaybeRunHelper(const std::wstring& exe_path);

// Launches `exe_path` elevated via ShellExecuteExW("runas") to apply the rule
// for |normalized_program| and waits for completion. Call from a worker thread.
ElevationResult LaunchElevatedUpdate(HWND parent_hwnd,
                                     const std::wstring& exe_path,
                                     const std::wstring& normalized_program);

}  // namespace firewall

#endif  // RUNNER_FIREWALL_ELEVATION_H_

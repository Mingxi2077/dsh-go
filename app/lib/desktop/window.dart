// The desktop window (docs/design/desktop.md): no system title bar, a minimum size, where it
// was last, and a tray icon that keeps the app, and the host behind it, running when the window
// is closed. The screens draw their own title bar and use this for what it does:
//
//   DesktopWindow.instance.dragArea(child: ...)   the bar's empty part moves the window
//   .minimize() / .toggleMaximize() / .close()    the system buttons; close hides to the tray
//   .isMaximized                                  the maximise button's icon
//   .onPairRequested                              the tray's 配对手机 (see [consumePairRequest])
//
// Nothing here runs off the desktop: [init] does nothing there.

import 'dart:async';
import 'dart:io' show File, PathNotFoundException, Platform, Process, exit;

import 'package:flutter/foundation.dart' show ValueListenable, visibleForTesting;
import 'package:flutter/widgets.dart';
import 'package:screen_retriever/screen_retriever.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:tray_manager/tray_manager.dart';
import 'package:window_manager/window_manager.dart';

import '../l10n/l10n.dart';
import '../state/locale_state.dart' show AppLanguageController;
import 'platform.dart';
import 'window_controls.dart';
import 'windows_channel.dart';

enum TrayCloseMode { instant, smart, eco }

class DesktopWindow with WindowListener, TrayListener implements WindowControls {
  DesktopWindow._();

  static final instance = DesktopWindow._();

  @visibleForTesting
  static bool reachable(Rect rect, Rect area) {
    final overlap = area.intersect(rect);
    final title = area.intersect(Rect.fromLTWH(rect.left, rect.top, rect.width, 40));
    return overlap.width >= 120 && overlap.height >= 60 && title.height >= 24;
  }

  static const minimumSize = Size(880, 600);
  static const _defaultSize = Size(1180, 760);
  static const _closeToTrayKey = 'desktop.close_to_tray';
  static const _boundsKey = 'desktop.window_bounds';
  static const _maximizedKey = 'desktop.window_maximized';
  static const _windowsChannel = windowsChannel;

  /// Asset path under `data/flutter_assets/` passed to `tray_manager`.
  @visibleForTesting
  static String trayIconAsset({bool? isLinux}) =>
      (isLinux ?? Platform.isLinux) ? 'desktop/app_icon.png' : 'desktop/app_icon.ico';

  /// XDG autostart desktop-entry path (`$XDG_CONFIG_HOME/autostart/dsh-go.desktop`
  /// or `$HOME/.config/autostart/dsh-go.desktop`), or null when neither is set.
  @visibleForTesting
  static String? linuxAutoStartPath({Map<String, String>? environment}) {
    final env = environment ?? Platform.environment;
    final xdg = env['XDG_CONFIG_HOME']?.trim();
    final String configDir;
    if (xdg != null && xdg.isNotEmpty) {
      configDir = xdg.replaceFirst(RegExp(r'[\\/]+$'), '');
    } else {
      final home = env['HOME']?.trim();
      if (home == null || home.isEmpty) return null;
      configDir = '${home.replaceFirst(RegExp(r'[\\/]+$'), '')}/.config';
    }
    return '$configDir/autostart/dsh-go.desktop';
  }

  /// Executable path written into Linux XDG autostart. Inside an AppImage,
  /// `Platform.resolvedExecutable` points at an ephemeral `/tmp/.mount_*` path
  /// that disappears on exit, so prefer the persistent `APPIMAGE` file path.
  @visibleForTesting
  static String linuxAutoStartExecutable({String? resolvedExecutable, Map<String, String>? environment}) {
    final env = environment ?? Platform.environment;
    final appImage = env['APPIMAGE']?.trim();
    if (appImage != null && appImage.isNotEmpty && !appImage.contains('\n') && !appImage.contains('\r')) {
      return appImage;
    }
    return resolvedExecutable ?? Platform.resolvedExecutable;
  }

  /// Freedesktop `.desktop` file content for Linux login autostart.
  @visibleForTesting
  static String linuxAutoStartEntry(String executable) {
    final trimmed = executable.trim();
    if (trimmed.isEmpty || trimmed.contains('\n') || trimmed.contains('\r')) {
      throw ArgumentError.value(executable, 'executable', 'must be a non-empty single-line path');
    }
    return '[Desktop Entry]\n'
        'Type=Application\n'
        'Version=1.0\n'
        'Name=DSH Go\n'
        'Exec=${_escapeDesktopExecArg(trimmed)} --minimized\n'
        'Terminal=false\n'
        'X-GNOME-Autostart-enabled=true\n';
  }

  static String _escapeDesktopExecArg(String value) {
    final out = StringBuffer('"');
    for (var i = 0; i < value.length; i++) {
      switch (value[i]) {
        case r'\':
          out.write(r'\\\\');
        case '"':
          out.write(r'\\"');
        case r'$':
          out.write(r'\\$');
        case '`':
          out.write(r'\\`');
        case '%':
          out.write('%%');
        default:
          out.write(value[i]);
      }
    }
    out.write('"');
    return out.toString();
  }

  final isMaximized = ValueNotifier(false);

  @override
  ValueListenable<bool> get maximized => isMaximized;

  @override
  bool get drawsKeys => true;

  /// Closing the window hides it to the tray (设置). Off, closing quits.
  final closeToTray = ValueNotifier(true);
  final standaloneTray = ValueNotifier(false);
  final trayCloseMode = ValueNotifier(TrayCloseMode.smart);
  static const _trayModeKey = 'desktop.tray_close_mode';
  Timer? _releaseTimer;
  int _hideGeneration = 0;
  bool Function()? canReleaseUi;
  int Function()? draftRevision;
  Future<bool> Function()? saveBeforeRelease;

  /// Launch minimized to the system tray on sign-in (Windows HKCU Run / Linux XDG autostart).
  final autoStart = ValueNotifier(false);

  final _pairRequests = StreamController<void>.broadcast();
  final _updateCheckRequests = StreamController<void>.broadcast();
  bool _pairPending = false;
  bool _updateCheckPending = false;
  bool _trayReady = false;
  bool _nativeWindowsTray = false;
  bool _softwareRender = false;
  bool _switchingRenderMode = false;
  Locale? _trayLocale;
  Brightness? _syncedBrightness;
  bool _quitting = false;
  int _quitAttempt = 0;
  Timer? _saveBounds;
  SharedPreferences? _prefs;

  /// Runs once right before the window is destroyed and the process exits (not when hiding to the tray).
  Future<bool> Function()? onBeforeQuit;
  void Function()? onQuitCancelled;

  @visibleForTesting
  bool get isTrayReady => _trayReady;

  @visibleForTesting
  bool get isSoftwareRender => _softwareRender;

  @visibleForTesting
  void Function(int code) debugExit = exit;

  @visibleForTesting
  Duration debugQuitGrace = const Duration(seconds: 2);

  // The tray helper and installer wait longer than this outer deadline.
  static const _quitTimeout = Duration(seconds: 78);

  @visibleForTesting
  Duration debugBeforeQuitTimeout = _quitTimeout;

  @visibleForTesting
  bool? debugUseNativeWindowsTray;

  @visibleForTesting
  bool? debugIsWindows;

  @visibleForTesting
  bool? debugIsLinux;

  @visibleForTesting
  Map<String, String>? debugEnvironment;

  @visibleForTesting
  String? debugResolvedExecutable;

  @visibleForTesting
  Future<bool> Function()? debugLinuxTrayHostAvailable;

  /// The tray menu's 配对手机: the screens show the pairing page. The window is already in front.
  Stream<void> get onPairRequested => _pairRequests.stream;

  /// True once if a pairing was asked for before anyone listened (the window may have been hidden
  /// and the screens not built yet).
  bool consumePairRequest() {
    final pending = _pairPending;
    _pairPending = false;
    return pending;
  }

  /// The tray menu's 检查更新: the app brings itself forward and runs an interactive update check.
  Stream<void> get onUpdateCheckRequested => _updateCheckRequests.stream;

  /// True once if an update check was asked for before anyone listened.
  bool consumeUpdateCheckRequest() {
    final pending = _updateCheckPending;
    _updateCheckPending = false;
    return pending;
  }

  /// Sets the window up and shows it where it was. Call once, before `runApp`.
  Future<void> init({bool startMinimized = false}) async {
    if (!isDesktop) return;
    final prefs = _prefs = await SharedPreferences.getInstance();
    closeToTray.value = prefs.getBool(_closeToTrayKey) ?? true;
    trayCloseMode.value = TrayCloseMode.values.asNameMap()[prefs.getString(_trayModeKey)] ?? TrayCloseMode.smart;
    await _syncAutoStart();
    // Resolve startup language before creating the tray menu so English systems never start with Chinese labels.
    AppLocale.use(
      AppLocale.resolve(AppLanguageController.initial.locale, WidgetsBinding.instance.platformDispatcher.locales),
    );
    await windowManager.ensureInitialized();
    await windowManager.setPreventClose(true);
    windowManager.addListener(this);
    final bounds = await _storedBounds(prefs);
    final maximized = prefs.getBool(_maximizedKey) ?? false;
    await windowManager.waitUntilReadyToShow(
      WindowOptions(
        size: bounds?.size ?? _defaultSize,
        minimumSize: minimumSize,
        center: bounds == null,
        titleBarStyle: TitleBarStyle.hidden,
        windowButtonVisibility: false,
      ),
      () async {
        if (bounds != null) await windowManager.setBounds(bounds);
        if (!startMinimized) {
          if (maximized) await windowManager.maximize();
          await windowManager.show();
          await windowManager.focus();
        }
      },
    );
    isMaximized.value = !startMinimized && maximized;
    await _initTray();
    if (startMinimized && !_trayReady) {
      await bringForward();
    } else if (startMinimized) {
      _scheduleRelease();
    }
  }

  Future<void> setTrayCloseMode(TrayCloseMode mode) async {
    trayCloseMode.value = mode;
    _cancelRelease();
    await _prefs?.setString(_trayModeKey, mode.name);
  }

  Future<void> setCloseToTray(bool value) async {
    if (!value) _cancelRelease();
    closeToTray.value = value;
    await _prefs?.setBool(_closeToTrayKey, value);
  }

  bool get _isWindows => debugIsWindows ?? Platform.isWindows;
  bool get _isLinux => debugIsLinux ?? Platform.isLinux;

  /// Whether this window is running on Linux (overridable in tests via [debugIsLinux]).
  bool get isLinux => _isLinux;

  /// Matches native GTK3 chrome (AppIndicator tray menu, file chooser dialogs) to the app theme on Linux.
  Future<void> syncBrightness(Brightness brightness) async {
    if (!_isLinux || _syncedBrightness == brightness) return;
    _syncedBrightness = brightness;
    try {
      await windowManager.setBrightness(brightness);
    } on Object {
      // Tests and older runners without setBrightness keep running silently.
    }
  }

  Future<bool> setAutoStart(bool value) async {
    if (_isWindows) {
      try {
        final ok = await _windowsChannel.invokeMethod<bool>('setAutoStart', {'enabled': value});
        if (ok == true) {
          autoStart.value = value;
          if (standaloneTray.value) await refreshTrayMenu(locale: _trayLocale);
          return true;
        }
      } on Object catch (e, s) {
        debugPrint('Auto-start update failed: $e\n$s');
      }
      return false;
    }
    if (_isLinux) {
      return _setLinuxAutoStart(value);
    }
    return false;
  }

  Future<bool> _setLinuxAutoStart(bool value) async {
    final path = linuxAutoStartPath(environment: debugEnvironment);
    if (path == null) return false;
    final file = File(path);
    try {
      if (value) {
        final executable = linuxAutoStartExecutable(
          resolvedExecutable: debugResolvedExecutable,
          environment: debugEnvironment,
        );
        final content = linuxAutoStartEntry(executable);
        await file.parent.create(recursive: true);
        await file.writeAsString(content);
      } else {
        try {
          await file.delete();
        } on PathNotFoundException {
          // Already absent: disabling auto-start is idempotent.
        }
      }
      autoStart.value = value;
      return true;
    } on Object catch (e, s) {
      debugPrint('Linux auto-start update failed: $e\n$s');
    }
    return false;
  }

  Future<void> _syncAutoStart() async {
    if (_isWindows) {
      try {
        final enabled = await _windowsChannel.invokeMethod<bool>('getAutoStart');
        if (enabled != null) {
          autoStart.value = enabled;
        }
      } on Object {
        // Older runners or tests without getAutoStart leave the default false.
      }
      return;
    }
    if (_isLinux) {
      final path = linuxAutoStartPath(environment: debugEnvironment);
      if (path == null) return;
      try {
        autoStart.value = await File(path).exists();
      } on Object {
        // Unreadable autostart directory leaves the default false.
      }
    }
  }

  Widget dragArea({required Widget child}) => isDesktop ? DragToMoveArea(child: child) : child;

  /// Edges and corners that resize a window drawn without a frame.
  Widget resizeArea({required Widget child, double resizeEdgeSize = 5}) =>
      isDesktop ? DragToResizeArea(resizeEdgeSize: resizeEdgeSize, child: child) : child;

  @override
  void minimize() => unawaited(windowManager.minimize());

  @override
  void startDragging() => unawaited(windowManager.startDragging());

  @override
  void toggleMaximize() => unawaited(_toggleMaximize());

  Future<void> _toggleMaximize() async {
    // Query live native state so Aero Snap / Win+Up never leaves isMaximized stale.
    final maximized = await windowManager.isMaximized();
    if (maximized) {
      await windowManager.unmaximize();
      isMaximized.value = false;
    } else {
      await windowManager.maximize();
      isMaximized.value = true;
    }
  }

  /// The close button: to the tray if that is on and there is one, else quit.
  @override
  void close() => unawaited(closeToTray.value && _trayReady ? _hide() : quit());

  Future<void> _hide() async {
    _cancelRelease();
    final generation = _hideGeneration;
    await windowManager.hide();
    if (generation == _hideGeneration) _scheduleRelease();
  }

  void _cancelRelease() {
    _hideGeneration++;
    _releaseTimer?.cancel();
    _releaseTimer = null;
  }

  void _scheduleRelease({bool deferred = false}) {
    if (_quitting || !standaloneTray.value || !closeToTray.value || trayCloseMode.value == TrayCloseMode.instant) {
      return;
    }
    final generation = _hideGeneration;
    final delay = deferred
        ? const Duration(seconds: 30)
        : trayCloseMode.value == TrayCloseMode.smart
        ? const Duration(minutes: 10)
        : Duration.zero;
    _releaseTimer = Timer(delay, () => unawaited(_releaseIfHidden(generation)));
  }

  Future<void> _releaseIfHidden(int generation) async {
    bool current() => generation == _hideGeneration && !_quitting && standaloneTray.value && closeToTray.value;
    bool safe() => _trayReady && !_switchingRenderMode && (canReleaseUi?.call() ?? true);
    try {
      if (await windowManager.isVisible() || !current()) return;
      if (!safe()) {
        _scheduleRelease(deferred: true);
        return;
      }
      await _saveNow();
      if (!current() || await windowManager.isVisible() || !current()) return;
      final saved = await saveBeforeRelease?.call() ?? true;
      if (!current()) return;
      if (!saved || !safe()) {
        _scheduleRelease(deferred: true);
        return;
      }
      final revision = draftRevision?.call();
      bool unchanged() => current() && safe() && revision == draftRevision?.call();
      var committed = false;
      var preventCloseChanged = false;
      String? outcome;
      try {
        outcome = await _windowsChannel
            .invokeMethod<String>('trayUiReleasing')
            .timeout(const Duration(milliseconds: 350), onTimeout: () => 'lost');
        if (outcome != 'accepted' || !unchanged() || await windowManager.isVisible() || !unchanged()) return;
        await windowManager.setPreventClose(false);
        preventCloseChanged = true;
        if (!unchanged() || await windowManager.isVisible() || !unchanged()) return;
        // The peer may have exited during the asynchronous window checks.
        final confirmed = await _windowsChannel
            .invokeMethod<bool>('trayUiReleaseConfirm')
            .timeout(const Duration(seconds: 2));
        if (confirmed != true || !unchanged()) return;
        committed = true;
        _quitting = true;
        _cancelRelease();
        await _exitUi(preventCloseCleared: true);
      } finally {
        // Even a timed-out call may have reached the receiver.
        if (!committed) {
          if (outcome != 'refused') await _cancelNativeRelease(lost: outcome != 'accepted');
          if (preventCloseChanged && !_quitting) await windowManager.setPreventClose(true);
          if (current()) _scheduleRelease(deferred: true);
        }
      }
    } on Object catch (error, stack) {
      debugPrint('UI release failed: $error\n$stack');
      if (current() && !(_releaseTimer?.isActive ?? false)) _scheduleRelease(deferred: true);
    }
  }

  Future<void> _cancelNativeRelease({required bool lost}) async {
    try {
      final restored = await _windowsChannel
          .invokeMethod<bool>('trayUiReleaseCancel')
          .timeout(const Duration(seconds: 2));
      if (restored == true && !lost) return;
    } on Object catch (error) {
      debugPrint('Tray release cancellation failed: $error');
    }
    await _trayLost();
    // Dart can time out even when the native cancel eventually succeeds.
    if (!_quitting) await _windowsChannel.invokeMethod<void>('trayRecover');
  }

  Future<void> _trayLost() async {
    _cancelRelease();
    _trayReady = false;
    standaloneTray.value = false;
    if (!_quitting) await bringForward();
  }

  @override
  void onWindowFocus() => _cancelRelease();

  @override
  void onWindowRestore() => _cancelRelease();

  // window_manager dispatches Windows show through its generic event hook.
  @override
  void onWindowEvent(String eventName) {
    if (eventName == 'show') onWindowShow();
  }

  void onWindowShow() => _cancelRelease();

  /// Shows the window and brings it to the front, from the tray or a second start.
  Future<void> bringForward() async {
    _cancelRelease();
    if (await windowManager.isMinimized()) await windowManager.restore();
    await windowManager.show();
    await windowManager.focus();
  }

  Future<void> quit() async {
    if (_quitting) return;
    final attempt = ++_quitAttempt;
    _cancelRelease();
    _quitting = true;
    try {
      if (_useNativeWindowsTray) await _windowsChannel.invokeMethod<void>('trayQuitBegin');
      await _saveNow();
    } on Object {
      // Saving bounds must never block exiting.
    }
    try {
      // Hide immediately so the window never lingers frozen or shows "Not Responding" during teardown.
      await windowManager.hide();
    } on Object {
      // Ignore if the window channel is already gone.
    }
    Future<bool>? stopFuture;
    try {
      stopFuture = onBeforeQuit?.call();
      if (stopFuture != null && !await stopFuture.timeout(debugBeforeQuitTimeout)) {
        throw StateError('Host shutdown was not confirmed');
      }
    } on Object catch (error) {
      debugPrint('Quit cancelled: $error');
      final cancelled = _cancelQuit(attempt: attempt);
      // A timeout leaves the stop running. Only its owning Quit may release the Host latches.
      if (error is TimeoutException && stopFuture != null) {
        unawaited(
          stopFuture
              .then<void>((stopped) {
                if (stopped && !_quitting && attempt == _quitAttempt) onQuitCancelled?.call();
              })
              .catchError((Object error) => debugPrint('Late Quit cleanup failed: $error')),
        );
      }
      return cancelled;
    }
    if (!await _destroyTray()) return _cancelQuit(attempt: attempt, hostStopped: stopFuture != null);
    await _exitUi();
  }

  Future<void> _cancelQuit({required int attempt, bool hostStopped = false}) async {
    if (attempt != _quitAttempt) return;
    _quitting = false;
    if (hostStopped) onQuitCancelled?.call();
    if (attempt != _quitAttempt || _quitting) return;
    await bringForward();
    if (attempt != _quitAttempt || _quitting) return;
    if (_useNativeWindowsTray) {
      final restored = await _windowsChannel.invokeMethod<bool>('trayQuitCancel');
      if (attempt != _quitAttempt || _quitting) return;
      if (standaloneTray.value && restored != true) return _trayLost();
    }
  }

  Future<void> _exitUi({bool preventCloseCleared = false}) async {
    windowManager.removeListener(this);
    try {
      if (!preventCloseCleared) await windowManager.setPreventClose(false);
      await windowManager.destroy();
    } on Object {
      // Fall through to process exit if the window channel is already gone.
    }
    // Give the Win32 message loop a brief turn to unwind WM_QUIT cleanly; fallback for runners that do not exit.
    if (debugQuitGrace > Duration.zero) {
      await Future<void>.delayed(debugQuitGrace);
    }
    debugExit(0);
  }

  Future<Rect?> _storedBounds(SharedPreferences prefs) async {
    final raw = prefs.getStringList(_boundsKey);
    if (raw == null || raw.length != 4) return null;
    final v = raw.map(double.tryParse).toList();
    if (v.any((e) => e == null)) return null;
    final rect = Rect.fromLTWH(v[0]!, v[1]!, v[2]!, v[3]!);
    if (rect.width < minimumSize.width || rect.height < minimumSize.height) return null;
    // A window left on a screen that is gone would open out of reach.
    try {
      final displays = await screenRetriever.getAllDisplays();
      final visible = displays.any((d) {
        final area = (d.visiblePosition ?? Offset.zero) & (d.visibleSize ?? d.size);
        return reachable(rect, area);
      });
      return visible ? rect : null;
    } on Object {
      return null;
    }
  }

  bool get _useNativeWindowsTray => debugUseNativeWindowsTray ?? _isWindows;

  List<Map<String, Object?>> _nativeMenuItems(L10n l10n) => [
    {'key': 'open', 'label': l10n.desktopWindowTrayOpen},
    {'key': 'pair', 'label': l10n.desktopWindowTrayPair},
    {'key': 'check_update', 'label': l10n.desktopWindowTrayCheckUpdate},
    {'separator': true},
    {
      'key': 'toggle_render_mode',
      'label': _softwareRender ? l10n.desktopWindowTrayHardwareRender : l10n.desktopWindowTraySoftwareRender,
    },
    {'separator': true},
    {'key': 'quit', 'label': l10n.desktopWindowTrayQuit},
  ];

  Future<void> _syncRenderMode() async {
    try {
      final raw = await _windowsChannel.invokeMethod<Object?>('getRenderMode');
      if (raw is Map) {
        _softwareRender = raw['effective'] == 'software';
      }
    } on Object {
      // Older runners or tests without getRenderMode keep the default hardware label.
    }
  }

  Future<void> _toggleRenderModeAndRestart() async {
    if (_quitting || _switchingRenderMode || !_nativeWindowsTray) return;
    _switchingRenderMode = true;
    final nextMode = _softwareRender ? 'auto' : 'software';
    try {
      if (!(canReleaseUi?.call() ?? true) || !(await saveBeforeRelease?.call() ?? true)) return;
      await _saveNow();
      final ok = await _windowsChannel.invokeMethod<bool>('setRenderMode', {'mode': nextMode, 'restart': true});
      if (ok == true) {
        _softwareRender = nextMode == 'software';
        if (_quitting) return;
        final attempt = ++_quitAttempt;
        _quitting = true;
        _cancelRelease();
        if (!await _destroyTray()) return await _cancelQuit(attempt: attempt);
        await _exitUi();
      }
    } on Object catch (e, s) {
      debugPrint('Render mode switch failed: $e\n$s');
    } finally {
      _switchingRenderMode = false;
    }
  }

  static String _windowsTrayIconPath() {
    final exeDir = File(Platform.resolvedExecutable).parent.path;
    return '$exeDir\\data\\flutter_assets\\desktop\\app_icon.ico';
  }

  /// Probes whether an active freedesktop StatusNotifier tray host is running on Linux.
  /// `tray_manager` 0.5.x reports success even when no panel displays AppIndicator icons
  /// (e.g. stock GNOME Wayland without an AppIndicator extension), which would otherwise
  /// hide the window with no tray to reopen it.
  Future<bool> _linuxTrayHostAvailable() async {
    final override = debugLinuxTrayHostAvailable;
    if (override != null) return override();
    try {
      final result = await Process.run('gdbus', const [
        'call',
        '--session',
        '--dest',
        'org.kde.StatusNotifierWatcher',
        '--object-path',
        '/StatusNotifierWatcher',
        '--method',
        'org.freedesktop.DBus.Properties.Get',
        'org.kde.StatusNotifierWatcher',
        'IsStatusNotifierHostRegistered',
      ]).timeout(const Duration(seconds: 2));
      if (result.exitCode != 0) return false;
      final out = result.stdout is String ? (result.stdout as String).toLowerCase() : '';
      return out.contains('true');
    } on Object {
      return false;
    }
  }

  Future<void> _initTray() async {
    if (_useNativeWindowsTray) {
      try {
        await _syncRenderMode();
        addWindowsCallHandler('onTrayAction', _onTrayActionCall);
        final ok = await _windowsChannel.invokeMethod<Object>('trayInit', {
          'autoStart': autoStart.value,
          'locale': appL10n.localeName,
          'iconPath': _windowsTrayIconPath(),
          'toolTip': appL10n.desktopWindowTrayTip,
          'items': _nativeMenuItems(appL10n),
        });
        if (ok == true || ok == 'standalone') {
          standaloneTray.value = ok == 'standalone';
          _nativeWindowsTray = true;
          _trayReady = true;
          return;
        }
        removeWindowsCallHandler('onTrayAction');
      } on Object catch (e, s) {
        // Explorer can accept a later NIM_ADD even when trayInit failed.
        debugPrint('Tray unavailable: $e\n$s');
      }
      return;
    }

    if (_isLinux && !await _linuxTrayHostAvailable()) {
      debugPrint('Tray unavailable: no active StatusNotifier host detected');
      return;
    }

    try {
      await trayManager.setIcon(trayIconAsset(isLinux: _isLinux));
      // tray_manager 0.5.x on Linux (AppIndicator) does not implement setToolTip and throws MissingPluginException.
      if (!_isLinux) {
        await trayManager.setToolTip(appL10n.desktopWindowTrayTip);
      }
      await _setTrayMenu(appL10n);
      trayManager.addListener(this);
      _nativeWindowsTray = false;
      _trayReady = true;
    } on Object catch (e, s) {
      // No tray (the shell lacks one): closing then quits, as it has nowhere to hide to.
      debugPrint('Tray unavailable: $e\n$s');
    }
  }

  Future<bool> _destroyTray() async {
    if (!_trayReady && !_nativeWindowsTray) return true;
    try {
      if (_nativeWindowsTray) {
        if (await _windowsChannel.invokeMethod<bool>('trayDestroy') != true) {
          debugPrint('Quit cancelled: standalone tray did not acknowledge quit');
          return false;
        }
        _nativeWindowsTray = false;
        removeWindowsCallHandler('onTrayAction');
      } else {
        trayManager.removeListener(this);
        await trayManager.destroy();
      }
    } on Object catch (error) {
      debugPrint('Tray shutdown failed: $error');
      if (_nativeWindowsTray) return false;
    }
    _trayReady = false;
    standaloneTray.value = false;
    return true;
  }

  /// The tray menu in the current language; call again after it changes.
  Future<void> _setTrayMenu(L10n l10n) => trayManager.setContextMenu(
    Menu(
      items: [
        MenuItem(key: 'open', label: l10n.desktopWindowTrayOpen),
        MenuItem(key: 'pair', label: l10n.desktopWindowTrayPair),
        if (!_isLinux) MenuItem(key: 'check_update', label: l10n.desktopWindowTrayCheckUpdate),
        MenuItem.separator(),
        MenuItem(key: 'quit', label: l10n.desktopWindowTrayQuit),
      ],
    ),
  );

  Future<void> refreshTrayMenu({Locale? locale}) async {
    _trayLocale = locale;
    if (!_trayReady) return;
    final l10n = locale == null ? appL10n : AppLocale.lookup(locale);
    try {
      if (_nativeWindowsTray) {
        final updated = await _windowsChannel.invokeMethod<bool>('trayUpdate', {
          'autoStart': autoStart.value,
          'locale': l10n.localeName,
          'toolTip': l10n.desktopWindowTrayTip,
          'items': _nativeMenuItems(l10n),
        });
        if (updated != true) await _trayLost();
      } else {
        if (!_isLinux) {
          await trayManager.setToolTip(l10n.desktopWindowTrayTip);
        }
        await _setTrayMenu(l10n);
      }
    } on Object catch (error) {
      debugPrint('Tray update failed: $error');
      if (_nativeWindowsTray) await _trayLost();
    }
  }

  Future<Object?> _onTrayActionCall(Object? arguments) async {
    if (arguments is String) {
      _handleTrayAction(arguments);
    }
    return null;
  }

  void _handleTrayAction(String key) {
    switch (key) {
      case 'restored':
      case 'restored_builtin':
      case 'restored_standalone':
        standaloneTray.value = key == 'restored_standalone';
        _nativeWindowsTray = true;
        _trayReady = true;
        unawaited(refreshTrayMenu(locale: _trayLocale));
      case 'unavailable':
        unawaited(_trayLost());
      case 'open':
        unawaited(bringForward());
      case 'pair':
        _pairPending = !_pairRequests.hasListener;
        unawaited(bringForward());
        _pairRequests.add(null);
      case 'check_update':
        _updateCheckPending = !_updateCheckRequests.hasListener;
        unawaited(bringForward());
        _updateCheckRequests.add(null);
      case 'toggle_render_mode':
        unawaited(_toggleRenderModeAndRestart());
      case 'quit':
        unawaited(quit());
    }
  }

  @visibleForTesting
  Future<void> debugInitTray() => _initTray();

  @visibleForTesting
  Future<void> debugSyncAutoStart() => _syncAutoStart();

  @visibleForTesting
  void debugReset() {
    _cancelRelease();
    canReleaseUi = null;
    draftRevision = null;
    saveBeforeRelease = null;
    standaloneTray.value = false;
    trayCloseMode.value = TrayCloseMode.smart;
    _saveBounds?.cancel();
    _saveBounds = null;
    _prefs = null;
    _pairPending = false;
    _updateCheckPending = false;
    _trayReady = false;
    _nativeWindowsTray = false;
    _softwareRender = false;
    _switchingRenderMode = false;
    _trayLocale = null;
    _syncedBrightness = null;
    _quitting = false;
    _quitAttempt++;
    closeToTray.value = true;
    autoStart.value = false;
    isMaximized.value = false;
    onBeforeQuit = null;
    onQuitCancelled = null;
    debugUseNativeWindowsTray = null;
    debugIsWindows = null;
    debugIsLinux = null;
    debugEnvironment = null;
    debugResolvedExecutable = null;
    debugLinuxTrayHostAvailable = null;
    debugExit = exit;
    debugQuitGrace = const Duration(seconds: 2);
    debugBeforeQuitTimeout = _quitTimeout;
    removeWindowsCallHandler('onTrayAction');
  }

  Future<void> _saveNow() async {
    _saveBounds?.cancel();
    final prefs = _prefs;
    if (prefs == null) return;
    final maximized = await windowManager.isMaximized();
    await prefs.setBool(_maximizedKey, maximized);
    // The maximised rectangle would come back as the restored size.
    if (maximized || await windowManager.isMinimized()) return;
    final r = await windowManager.getBounds();
    await prefs.setStringList(_boundsKey, [r.left, r.top, r.width, r.height].map((e) => e.toString()).toList());
  }

  void _saveSoon() {
    _saveBounds?.cancel();
    _saveBounds = Timer(const Duration(milliseconds: 500), () => unawaited(_saveNow()));
  }

  @override
  void onWindowClose() => close();

  @override
  void onWindowMaximize() {
    isMaximized.value = true;
    _saveSoon();
  }

  @override
  void onWindowUnmaximize() {
    isMaximized.value = false;
    _saveSoon();
  }

  @override
  void onWindowResized() => _saveSoon();

  @override
  void onWindowMoved() => _saveSoon();

  @override
  void onTrayIconMouseDown() => unawaited(bringForward());

  @override
  void onTrayIconRightMouseDown() => unawaited(trayManager.popUpContextMenu());

  @override
  void onTrayMenuItemClick(MenuItem menuItem) {
    final key = menuItem.key;
    if (key != null) _handleTrayAction(key);
  }
}

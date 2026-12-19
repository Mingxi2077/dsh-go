// The desktop window (docs/design/desktop.md): no system title bar, a minimum size, where it
// was last, and a tray icon unless the independent host owns it.
// The screens draw their own title bar:
//
//   DesktopWindow.instance.dragArea(child: ...)   the bar's empty part moves the window
//   .minimize() / .toggleMaximize() / .close()    the system buttons; close hides to the tray
//   .isMaximized                                  the maximise button's icon
//   .onPairRequested                              the tray's 配对手机 (see [consumePairRequest])
//
// Nothing here runs off the desktop: [init] does nothing there.

import 'dart:async';
import 'dart:io' show File, Platform, exit;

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

  static const uiExitTimeout = Duration(milliseconds: 250);
  static const minimumSize = Size(880, 600);
  static const _defaultSize = Size(1180, 760);
  static const _trayIcon = 'desktop/app_icon.ico';
  static const _closeToTrayKey = 'desktop.close_to_tray';
  static const _trayCloseModeKey = 'desktop.tray_close_mode';
  static const _boundsKey = 'desktop.window_bounds';
  static const _maximizedKey = 'desktop.window_maximized';
  static const _windowsChannel = windowsChannel;

  final isMaximized = ValueNotifier(false);

  @override
  ValueListenable<bool> get maximized => isMaximized;

  @override
  bool get drawsKeys => true;

  /// Closing the window hides it to the tray (设置). Off, closing quits.
  final closeToTray = ValueNotifier(true);
  final trayCloseMode = ValueNotifier(TrayCloseMode.smart);
  final hostOwnsTray = ValueNotifier(false);
  final hiddenToTray = ValueNotifier(false);
  Future<void> Function()? _uiExiting;
  Timer? _releaseTimer;

  @visibleForTesting
  Duration debugTrayReleaseDelay = const Duration(minutes: 10);

  /// Launch minimized to the system tray on Windows sign-in (HKCU Run).
  final autoStart = ValueNotifier(false);
  Future<bool> Function(bool?)? _hostAutoStart;
  bool _runnerAutoStart = true;
  int _autoStartRequest = 0;

  final _pairRequests = StreamController<void>.broadcast();
  final _updateCheckRequests = StreamController<void>.broadcast();
  bool _pairPending = false;
  bool _updateCheckPending = false;
  bool _trayReady = false;
  bool _deferredMinimized = false;
  Future<void> Function()? _flushDrafts;
  Future<void> Function(Map<String, String>)? _updateHostTray;
  Future<String?> Function()? _takeHostAction;
  Future<String?> Function()? _takingAction;
  bool _nativeWindowsTray = false;
  bool _softwareRender = false;
  bool _switchingRenderMode = false;
  Locale? _trayLocale;
  bool _quitting = false;
  Timer? _saveBounds;
  SharedPreferences? _prefs;

  /// Stops the host on explicit quit, not when hiding or releasing just the UI.
  Future<void> Function()? onBeforeQuit;

  @visibleForTesting
  bool get isTrayReady => _trayReady;

  @visibleForTesting
  bool get isSoftwareRender => _softwareRender;

  @visibleForTesting
  void Function(int code) debugExit = exit;

  @visibleForTesting
  Duration debugQuitGrace = const Duration(seconds: 2);

  @visibleForTesting
  Duration debugBeforeQuitTimeout = const Duration(milliseconds: 2500);

  @visibleForTesting
  bool? debugUseNativeWindowsTray;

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
  Future<void> init({bool startMinimized = false, bool deferTray = false}) async {
    if (!isDesktop) return;
    final prefs = _prefs = await SharedPreferences.getInstance();
    closeToTray.value = prefs.getBool(_closeToTrayKey) ?? true;
    final mode = prefs.getString(_trayCloseModeKey);
    trayCloseMode.value = TrayCloseMode.values.where((m) => m.name == mode).firstOrNull ?? TrayCloseMode.smart;
    _runnerAutoStart = !deferTray;
    if (!deferTray) await _syncAutoStart();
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
    hiddenToTray.value = startMinimized;
    _deferredMinimized = startMinimized;
    if (!deferTray) await _useFlutterTray();
  }

  Future<void> _useFlutterTray() async {
    if (!_trayReady) await _initTray();
    if (_deferredMinimized && !_trayReady) await bringForward();
    _deferredMinimized = false;
  }

  Future<void> setHostTray(
    bool hostOwnsTray, {
    required Future<void> Function() flushDrafts,
    Future<void> Function(Map<String, String>)? updateMenu,
    Future<String?> Function()? takeAction,
    Future<void> Function()? uiExiting,
    bool runnerAutoStart = true,
    bool? initialAutoStart,
    Future<bool> Function(bool?)? hostAutoStart,
  }) async {
    if (_quitting) return;
    _autoStartRequest++;
    final wasRunner = _runnerAutoStart;
    _runnerAutoStart = runnerAutoStart && !hostOwnsTray && hostAutoStart == null;
    _hostAutoStart = hostAutoStart;
    if (initialAutoStart != null) autoStart.value = initialAutoStart;
    this.hostOwnsTray.value = hostOwnsTray;
    _flushDrafts = hostOwnsTray ? flushDrafts : null;
    _updateHostTray = hostOwnsTray ? updateMenu : null;
    _takeHostAction = hostOwnsTray ? takeAction : null;
    _uiExiting = hostOwnsTray ? uiExiting : null;
    if (hostOwnsTray) {
      _deferredMinimized = false;
      await _destroyTray();
    } else {
      _cancelRelease();
      if (_runnerAutoStart && !wasRunner) await _syncAutoStart();
      await _useFlutterTray();
    }
  }

  Future<void> setCloseToTray(bool value) async {
    closeToTray.value = value;
    await _prefs?.setBool(_closeToTrayKey, value);
  }

  Future<void> setTrayCloseMode(TrayCloseMode mode) async {
    trayCloseMode.value = mode;
    await _prefs?.setString(_trayCloseModeKey, mode.name);
  }

  Future<void> refreshHostAutoStart() async {
    if (_hostAutoStart != null) await _requestAutoStart(null);
  }

  Future<bool> _requestAutoStart(bool? value) async {
    final request = ++_autoStartRequest;
    try {
      final enabled = await _hostAutoStart!(value);
      if (request != _autoStartRequest) return false;
      autoStart.value = enabled;
      return value == null || enabled == value;
    } on Object catch (error) {
      debugPrint('Host auto-start: $error');
      return false;
    }
  }

  Future<bool> setAutoStart(bool value) async {
    if (_hostAutoStart != null) return _requestAutoStart(value);
    if (!_runnerAutoStart) return false;
    if (!Platform.isWindows) {
      autoStart.value = value;
      return true;
    }
    try {
      final ok = await _windowsChannel.invokeMethod<bool>('setAutoStart', {'enabled': value});
      if (ok == true) {
        autoStart.value = value;
        return true;
      }
    } on Object catch (e, s) {
      debugPrint('Auto-start update failed: $e\n$s');
    }
    return false;
  }

  Future<void> _syncAutoStart() async {
    if (!Platform.isWindows) return;
    try {
      final enabled = await _windowsChannel.invokeMethod<bool>('getAutoStart');
      if (enabled != null) {
        autoStart.value = enabled;
      }
    } on Object {
      // Older runners or tests without getAutoStart leave the default false.
    }
  }

  Widget dragArea({required Widget child}) => isDesktop ? DragToMoveArea(child: child) : child;

  /// Edges and corners that resize a window drawn without a frame.
  Widget resizeArea({required Widget child}) => isDesktop ? DragToResizeArea(child: child) : child;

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

  @override
  void close() {
    if (_quitting) return;
    if (!closeToTray.value) {
      unawaited(quit());
    } else if (_trayReady) {
      hiddenToTray.value = true;
      unawaited(windowManager.hide());
    } else if (!hostOwnsTray.value || trayCloseMode.value == TrayCloseMode.eco) {
      unawaited(_exit(keepHost: hostOwnsTray.value));
    } else {
      _cancelRelease();
      hiddenToTray.value = true;
      if (trayCloseMode.value == TrayCloseMode.smart) {
        late final Timer timer;
        _releaseTimer = timer = Timer(debugTrayReleaseDelay, () async {
          final visible = await windowManager.isVisible();
          // Focus or another close can supersede even an already firing timer.
          if (timer != _releaseTimer) return;
          _releaseTimer = null;
          if (visible) {
            _restored();
          } else {
            await _exit(keepHost: true);
          }
        });
      }
      unawaited(Future.wait([windowManager.hide(), _saveNow(), _flushDrafts!()]));
    }
  }

  void _cancelRelease() {
    _releaseTimer?.cancel();
    _releaseTimer = null;
  }

  @override
  void onWindowEvent(String eventName) {
    if (eventName == 'show') _restored();
  }

  @override
  void onWindowRestore() => _restored();

  void _restored() {
    _cancelRelease();
    if (!_quitting) hiddenToTray.value = false;
  }

  Future<bool> hiddenWithHostTray() async => hostOwnsTray.value && !await windowManager.isVisible();

  Future<void> exitAfterHostStop() => _exit(keepHost: true);

  /// Shows the window and brings it to the front, from the tray or a second start.
  Future<void> bringForward() async {
    _restored();
    if (await windowManager.isMinimized()) await windowManager.restore();
    await windowManager.show();
    await windowManager.focus();
  }

  Future<void> quit() => _exit(keepHost: false);

  Future<void> _exit({required bool keepHost}) async {
    if (_quitting) return;
    _quitting = true;
    _cancelRelease();
    Future<void> step(Future<void> Function() action, [Duration timeout = const Duration(seconds: 2)]) async {
      try {
        await action().timeout(timeout);
      } on Object catch (error) {
        debugPrint('Desktop quit: $error');
      }
    }

    try {
      final notify = _uiExiting;
      if (keepHost && notify != null) {
        // The host must stop reusing this HWND before the first shutdown await.
        try {
          await notify().timeout(uiExitTimeout);
        } catch (_) {
          // Older hosts do not support the hand-off. Never hold up exit.
        }
      }
      await Future.wait([step(windowManager.hide), step(_saveNow), if (_flushDrafts case final flush?) step(flush)]);
      await step(_destroyTray);
      // WM_QUIT can end the process as soon as destroy runs. Only explicit quit/update stops the host.
      final beforeQuit = onBeforeQuit;
      if (!keepHost && beforeQuit != null) await step(beforeQuit, debugBeforeQuitTimeout);
      windowManager.removeListener(this);
      await step(() => windowManager.setPreventClose(false));
      await step(windowManager.destroy);
      if (debugQuitGrace > Duration.zero) await Future<void>.delayed(debugQuitGrace);
    } finally {
      debugExit(0);
    }
  }

  Future<Rect?> _storedBounds(SharedPreferences prefs) async {
    final raw = prefs.getStringList(_boundsKey);
    if (raw == null || raw.length != 4) return null;
    final v = raw.map(double.tryParse).toList();
    if (v.any((e) => e == null)) return null;
    final rect = Rect.fromLTWH(v[0]!, v[1]!, v[2]!, v[3]!);
    if (rect.width < minimumSize.width || rect.height < minimumSize.height) return null;
    // A window left on a screen that is gone would open out of reach.
    final displays = await screenRetriever.getAllDisplays();
    final visible = displays.any((d) {
      final area = (d.visiblePosition ?? Offset.zero) & (d.visibleSize ?? d.size);
      return reachable(rect, area);
    });
    return visible ? rect : null;
  }

  bool get _useNativeWindowsTray => debugUseNativeWindowsTray ?? Platform.isWindows;

  String _renderLabel(L10n l10n) =>
      _softwareRender ? l10n.desktopWindowTrayHardwareRender : l10n.desktopWindowTraySoftwareRender;

  Map<String, String> _hostMenu(L10n l10n) => {
    'open': l10n.desktopWindowTrayOpen,
    'pair': l10n.desktopWindowTrayPair,
    'checkUpdate': l10n.desktopWindowTrayCheckUpdate,
    'renderMode': _renderLabel(l10n),
    'autostart': l10n.desktopAutoStart,
    'quit': l10n.desktopWindowTrayQuit,
  };

  Future<Map<String, String>> hostTrayMenu() async {
    // The Rust path skips _initTray, so read the effective mode before registering.
    if (_useNativeWindowsTray) await _syncRenderMode();
    return _hostMenu(_trayLocale == null ? appL10n : AppLocale.lookup(_trayLocale!));
  }

  List<Map<String, Object?>> _nativeMenuItems(L10n l10n) => [
    {'key': 'open', 'label': l10n.desktopWindowTrayOpen},
    {'key': 'pair', 'label': l10n.desktopWindowTrayPair},
    {'key': 'check_update', 'label': l10n.desktopWindowTrayCheckUpdate},
    {'separator': true},
    {'key': 'toggle_render_mode', 'label': _renderLabel(l10n)},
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
    if (_quitting || _switchingRenderMode || (!_nativeWindowsTray && _updateHostTray == null)) return;
    _switchingRenderMode = true;
    final nextMode = _softwareRender ? 'auto' : 'software';
    try {
      final ok = await _windowsChannel.invokeMethod<bool>('setRenderMode', {'mode': nextMode, 'restart': true});
      if (ok == true) {
        _softwareRender = nextMode == 'software';
        if (_updateHostTray != null) await refreshTrayMenu(locale: _trayLocale);
        await quit();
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

  Future<void> _initTray() async {
    if (_useNativeWindowsTray) {
      try {
        await _syncRenderMode();
        addWindowsCallHandler('onTrayAction', _onTrayActionCall);
        final ok = await _windowsChannel.invokeMethod<bool>('trayInit', {
          'iconPath': _windowsTrayIconPath(),
          'toolTip': appL10n.desktopWindowTrayTip,
          'items': _nativeMenuItems(appL10n),
        });
        if (ok == true) {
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

    try {
      await trayManager.setIcon(_trayIcon);
      await trayManager.setToolTip(appL10n.desktopWindowTrayTip);
      await _setTrayMenu(appL10n);
      trayManager.addListener(this);
      _nativeWindowsTray = false;
      _trayReady = true;
    } on Object catch (e, s) {
      // No tray (the shell lacks one): closing then quits, as it has nowhere to hide to.
      debugPrint('Tray unavailable: $e\n$s');
    }
  }

  Future<void> _destroyTray() async {
    if (!_trayReady && !_nativeWindowsTray) return;
    _trayReady = false;
    try {
      if (_nativeWindowsTray) {
        _nativeWindowsTray = false;
        removeWindowsCallHandler('onTrayAction');
        await _windowsChannel.invokeMethod<void>('trayDestroy');
      } else {
        trayManager.removeListener(this);
        await trayManager.destroy();
      }
    } on Object {
      // Ignore shutdown errors while tearing down the tray.
    }
  }

  /// The tray menu in the current language; call again after it changes.
  Future<void> _setTrayMenu(L10n l10n) => trayManager.setContextMenu(
    Menu(
      items: [
        MenuItem(key: 'open', label: l10n.desktopWindowTrayOpen),
        MenuItem(key: 'pair', label: l10n.desktopWindowTrayPair),
        MenuItem(key: 'check_update', label: l10n.desktopWindowTrayCheckUpdate),
        MenuItem.separator(),
        MenuItem(key: 'quit', label: l10n.desktopWindowTrayQuit),
      ],
    ),
  );

  Future<void> refreshTrayMenu({Locale? locale}) async {
    _trayLocale = locale;
    final l10n = locale == null ? appL10n : AppLocale.lookup(locale);
    if (_updateHostTray case final update?) {
      await update(_hostMenu(l10n));
      return;
    }
    if (!_trayReady) return;
    try {
      if (_nativeWindowsTray) {
        await _windowsChannel.invokeMethod<void>('trayUpdate', {
          'toolTip': l10n.desktopWindowTrayTip,
          'items': _nativeMenuItems(l10n),
        });
      } else {
        await trayManager.setToolTip(l10n.desktopWindowTrayTip);
        await _setTrayMenu(l10n);
      }
    } on Object {
      // Keep running if the tray shell cannot be updated.
    }
  }

  void handleHostTrayAction(String action) {
    if (_quitting) return;
    switch (action) {
      case 'pair':
        _handleTrayAction('pair');
      case 'check-update':
        _handleTrayAction('check_update');
      case 'toggle-render':
        _handleTrayAction('toggle_render_mode');
    }
  }

  @override
  Future<void> onWindowFocus() async {
    _restored();
    final take = _takeHostAction;
    if (_quitting || (take != null && identical(take, _takingAction))) return;
    if (take == null) return refreshHostAutoStart();
    // A replacement connection must not wait for, or consume, the previous reply.
    _takingAction = take;
    final refresh = refreshHostAutoStart();
    try {
      final action = await take();
      if (identical(take, _takeHostAction) && action != null && action.isNotEmpty) handleHostTrayAction(action);
    } finally {
      if (identical(take, _takingAction)) _takingAction = null;
      await refresh;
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
        _nativeWindowsTray = true;
        _trayReady = true;
        unawaited(refreshTrayMenu(locale: _trayLocale));
      case 'unavailable':
        _trayReady = false;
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
  void debugReset() {
    _saveBounds?.cancel();
    _saveBounds = null;
    _cancelRelease();
    debugTrayReleaseDelay = const Duration(minutes: 10);
    trayCloseMode.value = TrayCloseMode.smart;
    hostOwnsTray.value = false;
    _runnerAutoStart = true;
    _hostAutoStart = null;
    _autoStartRequest++;
    _prefs = null;
    _pairPending = false;
    _updateCheckPending = false;
    _trayReady = false;
    _nativeWindowsTray = false;
    _softwareRender = false;
    _switchingRenderMode = false;
    _trayLocale = null;
    _quitting = false;
    closeToTray.value = true;
    autoStart.value = false;
    isMaximized.value = false;
    onBeforeQuit = null;
    _flushDrafts = null;
    _updateHostTray = null;
    _takeHostAction = _takingAction = null;
    _uiExiting = null;
    hiddenToTray.value = false;
    _deferredMinimized = false;
    debugUseNativeWindowsTray = null;
    debugExit = exit;
    debugQuitGrace = const Duration(seconds: 2);
    debugBeforeQuitTimeout = const Duration(milliseconds: 2500);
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

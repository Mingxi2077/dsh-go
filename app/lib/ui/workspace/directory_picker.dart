// Native mirror of the official in-app folder browser
// (`dsh-client-ui-directory-picker-browse`): a sheet with where to start
// (the home folder, the engine's default folder, the phone's storage, recent
// places), then a full page that walks the host's folders one level at a
// time through `directoryPicker/list` — breadcrumb capsules on top, folders
// only, 「新建文件夹」 through `directoryPicker/createDirectory`. Remote hosts
// browse their own disks through the same calls. This computer uses the
// filesystem directly: the agents-only client has no directory RPCs.

import 'dart:async';
import 'dart:ffi';
import 'dart:io' show Directory, Platform;
import 'dart:isolate';

import 'package:dsh_client/dsh_client.dart';
import 'package:ffi/ffi.dart';
import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

import '../../desktop/platform.dart';
import '../../l10n/l10n.dart';
import '../../runtime/local_paths.dart';
import '../../state/connection_state.dart';
import '../../state/hosts_state.dart' show HostKind, activeHostProvider;
import '../../state/sessions_state.dart' show localWorkspaceDir;
import '../../state/settings_state.dart';
import '../../state/workspaces_state.dart';
import '../common/app_sheet.dart';
import '../common/breadcrumb_row.dart';
import '../common/fade_in.dart';
import '../common/list_page_row.dart';
import '../common/sheet_title_bar.dart';
import '../features/feature_kit.dart' show QuietSpinner;
import '../features/feature_widgets.dart';
import '../providers/provider_widgets.dart' show FormBottomBar;
import '../shell/page_frame.dart';
import '../theme/app_icons.dart';
import '../theme/theme.dart';
import 'text_prompt.dart';
import 'workspace_format.dart';

// Query the mount table off the UI isolate. Never stat drive roots: that can
// spin up empty optical drives or wait for disconnected network shares.
List<String> _fixedDrives() {
  final kernel = DynamicLibrary.open('kernel32.dll');
  final mask = kernel.lookupFunction<Uint32 Function(), int Function()>('GetLogicalDrives')();
  final type = kernel.lookupFunction<Uint32 Function(Pointer<Utf16>), int Function(Pointer<Utf16>)>('GetDriveTypeW');
  return using((arena) {
    final drives = <String>[];
    for (var i = 0; i < 26; i++) {
      if ((mask & (1 << i)) == 0) continue;
      final path = '${String.fromCharCode(65 + i)}:\\';
      if (type(path.toNativeUtf16(allocator: arena)) == 3) drives.add(path); // DRIVE_FIXED
    }
    return drives;
  });
}

final localDrivesProvider = FutureProvider.autoDispose<List<String>>((ref) async {
  if (!Platform.isWindows) return const [];
  return Isolate.run(_fixedDrives);
});

// The desktop agent may be running without ever opening the DSH connection.
final _pickerConnectionProvider = Provider.autoDispose<HostConnection?>((ref) {
  if (isDesktop && ref.watch(activeHostProvider).isThisComputer && !ref.exists(activeConnectionProvider)) {
    final direct = ref.watch(thisHostAgentsConnectionProvider);
    if (direct != null) return direct;
  }
  final connection = ref.watch(activeConnectionProvider).value;
  if (isDesktop && connection?.isThisComputer == true && !ref.watch(activeHostProvider).isThisComputer) return null;
  return connection;
});

// A host switch or a client replacement retires the entire picker, including
// native dialogs and pages still awaiting a directory listing.
final _directoryTargetProvider = Provider.autoDispose<Object>((ref) {
  ref.watch(activeHostProvider);
  ref.watch(_pickerConnectionProvider.select((c) => c?.client));
  return Object();
});

final localDirectoryReaderProvider = Provider<Future<DirectoryLevel> Function(String?)>((ref) => _listLocal);

Future<DirectoryLevel> _listLocal(String? path) async {
  final home = Platform.environment[Platform.isWindows ? 'USERPROFILE' : 'HOME']!;
  final folder = Directory(path ?? home).absolute;
  DirectoryEntry entry(Directory dir) {
    final name = dir.path.substring(dir.path.lastIndexOf(Platform.pathSeparator) + 1);
    return DirectoryEntry(name: name.isEmpty ? dir.path : name, path: dir.path, hidden: name.startsWith('.'));
  }

  final crumbs = <DirectoryEntry>[];
  for (var dir = folder; ; dir = dir.parent) {
    crumbs.add(entry(dir));
    if (dir.path == dir.parent.path) break;
  }
  final entries = <DirectoryEntry>[];
  await for (final entity in folder.list()) {
    if (entity is Directory) entries.add(entry(entity));
  }
  entries.sort((a, b) => a.name.toLowerCase().compareTo(b.name.toLowerCase()));
  return DirectoryLevel(path: folder.path, home: home, crumbs: crumbs.reversed.toList(), entries: entries);
}

/// Picks a folder on the active host; null when dismissed. [confirmLabel]
/// is the verb on the browser's button (「添加」 → 「添加「dsh-app」」).
Future<String?> showDirectoryPicker(
  BuildContext context, {
  String? title,
  String? confirmLabel,
  Future<String?> Function(String title)? chooseDirectory,
  void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged,
}) async {
  final l10n = context.l10n;
  final container = ProviderScope.containerOf(context, listen: false);
  final owner = container.listen(_directoryTargetProvider, (_, _) {});
  final target = owner.read();
  try {
    final picked = await showAppSheet<String>(
      context,
      isScrollControlled: true,
      onRouteChanged: onRouteChanged,
      builder: (_) => DirectoryLocationsSheet(
        target: target,
        title: title ?? l10n.remoteDirectoryPickerTitle,
        chooseDirectory: chooseDirectory,
        confirmLabel: confirmLabel ?? l10n.remoteDirectoryChoose,
        onRouteChanged: onRouteChanged,
      ),
    );
    return context.mounted && target == owner.read() ? picked : null;
  } finally {
    owner.close();
  }
}

/// One place to start browsing from.
class DirectoryShortcut {
  const DirectoryShortcut(this.icon, this.title, this.path, {this.subtitle});

  final IconData icon;
  final String title;

  /// Null: the host's home folder (its path is known only after listing).
  final String? path;
  final String? subtitle;
}

/// Where to start: the home folder and the engine's default folder; on the
/// phone also its shared storage (when the engine can see it).
List<DirectoryShortcut> directoryShortcuts({required bool local, required bool phoneStorage, String? workingDir}) {
  if (local) {
    return [
      DirectoryShortcut(
        AppIcons.defaultFolder,
        appL10n.remoteDirectoryDefault,
        localWorkspaceDir,
        subtitle: displayPath(localWorkspaceDir, local: true),
      ),
      // HarmonyOS: the sandbox lets the engine at its default folder and no further.
      if (!LocalPaths.noGuest) DirectoryShortcut(AppIcons.home, appL10n.remoteDirectoryHome, localHome, subtitle: '~'),
      if (phoneStorage) ...[
        DirectoryShortcut(AppIcons.phoneStorage, appL10n.remoteDirectoryPhoneStorage, phoneStorageRoot),
        DirectoryShortcut(
          AppIcons.downloads,
          appL10n.remoteDirectoryDownloads,
          '$phoneStorageRoot/Download',
          subtitle: appL10n.remoteDirectoryDownloadsPath,
        ),
        DirectoryShortcut(
          AppIcons.document,
          appL10n.remoteDirectoryDocuments,
          '$phoneStorageRoot/Documents',
          subtitle: appL10n.remoteDirectoryDocumentsPath,
        ),
      ],
    ];
  }
  return [
    DirectoryShortcut(AppIcons.home, appL10n.remoteDirectoryHome, null, subtitle: '~'),
    if (workingDir != null && workingDir.isNotEmpty)
      DirectoryShortcut(AppIcons.defaultFolder, appL10n.remoteDirectoryDefault, workingDir, subtitle: workingDir),
  ];
}

// Local drives and agents-only sessions need no DSH endpoint. For a running
// DSH, keep its home/default shortcuts and native-picker fallback.
bool _browseLocally(HostConnection? conn, String? path) =>
    isDesktop && conn != null && conn.isThisComputer && (!conn.hasDsh || (path != null && _drivePath.hasMatch(path)));

bool _isPickerUnavailable(Object? error) =>
    error is DshRemoteException && error.code == WorkspaceErrors.pickerUnavailable;

// A desktop `dsh web` on loopback (how this computer's agent host starts it)
// mounts DSH's native picker and refuses `directoryPicker/list`. On this
// computer the app shares the host's disk, so its own system chooser picks
// the same paths; a paired computer's disk is not ours, so it keeps the error.
bool _canUseSystemPickerFallback(Object? error, HostConnection? conn) =>
    _isPickerUnavailable(error) && (conn?.isThisComputer ?? false);

/// The picker's first step (a sheet): places to start, recent places,
/// 「输入路径」.
class DirectoryLocationsSheet extends ConsumerStatefulWidget {
  const DirectoryLocationsSheet({
    super.key,
    required this.target,
    required this.title,
    required this.confirmLabel,
    this.chooseDirectory,
    this.onRouteChanged,
  });

  final Object target;
  final Future<String?> Function(String title)? chooseDirectory;

  final String title;
  final String confirmLabel;
  final void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged;

  @override
  ConsumerState<DirectoryLocationsSheet> createState() => _DirectoryLocationsSheetState();
}

class _DirectoryLocationsSheetState extends ConsumerState<DirectoryLocationsSheet> {
  bool _busy = false;
  bool get _sameTarget => widget.target == ref.read(_directoryTargetProvider);

  Future<void> _chooseNative() async {
    if (_busy || !_sameTarget) return;
    setState(() => _busy = true);
    try {
      final path =
          await (widget.chooseDirectory?.call(widget.title) ?? FilePicker.getDirectoryPath(dialogTitle: widget.title));
      if (path != null && mounted && _sameTarget) Navigator.of(context).pop(path);
    } catch (error) {
      if (mounted && _sameTarget) ScaffoldMessenger.of(context).showSnackBar(SnackBar(content: Text('$error')));
    } finally {
      if (mounted) setState(() => _busy = false);
    }
  }

  Future<void> _browse(String? path, {DirectoryLevel? initialLevel, Object? initialError}) async {
    if (_busy || !_sameTarget) return;
    final navigator = Navigator.of(context);
    final route = _DirectoryPickerRoute<String>(
      builder: (_) => DirectoryBrowserPage(
        target: widget.target,
        start: path,
        confirmLabel: widget.confirmLabel,
        onRouteChanged: widget.onRouteChanged,
        initialLevel: initialLevel,
        initialError: initialError,
      ),
      onRouteChanged: widget.onRouteChanged,
    );
    widget.onRouteChanged?.call(route, null);
    final picked = await navigator.push(route);
    widget.onRouteChanged?.call(route, null);
    if (picked != null && mounted && _sameTarget && navigator.mounted) navigator.pop(picked);
  }

  Future<void> _typePath() async {
    if (_busy) return;
    final path = await askFolderPath(context, onRouteChanged: widget.onRouteChanged);
    if (path == null || !mounted || !_sameTarget) return;
    final conn = ref.read(_pickerConnectionProvider);
    if (conn == null) return;
    if (_browseLocally(conn, path)) return _browse(path);
    // Without the browser the typed folder is the answer; the host checks it.
    if (!conn.hasDsh || !conn.client.canBrowseDirectories) {
      Navigator.of(context).pop(path);
      return;
    }
    final client = conn.client;
    setState(() => _busy = true);
    DirectoryLevel? level;
    Object? error;
    try {
      level = await client.browseDirectory(path);
    } catch (e) {
      error = e;
    } finally {
      if (mounted) setState(() => _busy = false);
    }
    if (!mounted || !_sameTarget) return;
    // Native-picker hosts advertise the endpoint on the carrier but refuse
    // `directoryPicker/list`; accept the typed path directly and let the host validate it.
    if (_isPickerUnavailable(error)) {
      Navigator.of(context).pop(path);
      return;
    }
    await _browse(path, initialLevel: level, initialError: error);
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    if (widget.target != ref.watch(_directoryTargetProvider)) return const SafeArea(child: FeatureOffline());
    final conn = ref.watch(_pickerConnectionProvider);
    final local = conn?.isLocal ?? true;
    final desktop = isDesktop && conn?.isThisComputer == true;
    final drives = desktop ? ref.watch(localDrivesProvider).value ?? const <String>[] : const <String>[];
    final phoneStorage = ref.watch(settingsProvider.select((s) => s.phoneStorage));
    final recent = ref.watch(workspacePrefsProvider.select((p) => p.recent));
    final shortcuts = directoryShortcuts(local: local, phoneStorage: phoneStorage, workingDir: conn?.workingDirectory);
    final canBrowse = desktop || (conn != null && conn.hasDsh && conn.client.canBrowseDirectories);
    final known = {for (final s in shortcuts) ?s.path};
    final places = [
      for (final p in recent)
        if (!known.contains(p)) p,
    ];

    const margin = EdgeInsets.fromLTRB(SheetTitleBar.inset, 0, SheetTitleBar.inset, 12);
    return SafeArea(
      top: false,
      child: ConstrainedBox(
        constraints: BoxConstraints(maxHeight: MediaQuery.sizeOf(context).height * 0.8),
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.stretch,
            children: [
              SheetTitleBar(widget.title),
              if (conn == null)
                const FeatureOffline()
              else ...[
                if (canBrowse)
                  SheetGroup(
                    title: l10n.remoteDirectoryLocations,
                    margin: margin,
                    children: [
                      if (desktop)
                        ListPageRow(
                          icon: AppIcons.folderOpen,
                          title: l10n.remoteDirectoryChooseInFileManager,
                          onTap: _chooseNative,
                        ),
                      for (final s in shortcuts)
                        ListPageRow(icon: s.icon, title: s.title, subtitle: s.subtitle, onTap: () => _browse(s.path)),
                    ],
                  ),
                if (drives.isNotEmpty)
                  SheetGroup(
                    title: l10n.computerThisComputer,
                    margin: margin,
                    children: [
                      for (final drive in drives)
                        ListPageRow(icon: AppIcons.computer, title: drive, onTap: () => _browse(drive)),
                    ],
                  ),
                if (canBrowse && places.isNotEmpty)
                  SheetGroup(
                    title: l10n.remoteDirectoryRecent,
                    margin: margin,
                    children: [
                      for (final p in places)
                        ListPageRow(
                          icon: AppIcons.history,
                          title: folderName(p),
                          subtitle: displayPath(p, local: local),
                          onTap: () => _browse(p),
                        ),
                    ],
                  ),
                SheetGroup(
                  margin: margin,
                  children: [
                    ListPageRow(
                      icon: AppIcons.enterPath,
                      title: l10n.remoteDirectoryEnterPath,
                      chevron: false,
                      onTap: _typePath,
                    ),
                  ],
                ),
              ],
              const SizedBox(height: 4),
            ],
          ),
        ),
      ),
    );
  }
}

/// Only this chosen browser reports its route, including an unrelated page
/// subsequently pushed above it. Other callers keep the same navigation.
class _DirectoryPickerRoute<T> extends MaterialPageRoute<T> {
  _DirectoryPickerRoute({required super.builder, this.onRouteChanged});
  final void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged;

  @override
  void didChangeNext(Route<dynamic>? nextRoute) {
    super.didChangeNext(nextRoute);
    onRouteChanged?.call(this, nextRoute);
  }
}

/// A Windows host's absolute path (C:/Users/me, C:\Users\me) and its drive root.
final _drivePath = RegExp(r'^[A-Za-z]:[\\/]');
final _driveRoot = RegExp(r'^[A-Za-z]:[\\/]$');

/// Asks for an absolute folder path, as the host writes it.
Future<String?> askFolderPath(
  BuildContext context, {
  String? confirm,
  void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged,
}) async {
  final l10n = context.l10n;
  final path = await showTextPrompt(
    context,
    title: l10n.remoteDirectoryEnterPath,
    hint: localWorkspaceDir,
    confirm: confirm ?? l10n.remoteDirectoryGo,
    mono: true,
    onRouteChanged: onRouteChanged,
    keyboardType: TextInputType.url,
    validate: (v) => v.startsWith('/') || _drivePath.hasMatch(v) ? null : l10n.remoteDirectoryAbsolutePath,
  );
  if (path == null || _driveRoot.hasMatch(path)) return path;
  return path.length > 1 && (path.endsWith('/') || path.endsWith(r'\')) ? path.substring(0, path.length - 1) : path;
}

/// Asks for a new folder's name.
Future<String?> askFolderName(
  BuildContext context, {
  required String parentName,
  void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged,
}) => showTextPrompt(
  context,
  title: context.l10n.remoteDirectoryNewFolder,
  caption: context.l10n.remoteDirectoryParentCaption(parentName),
  hint: context.l10n.remoteDirectoryFolderName,
  confirm: context.l10n.commonCreate,
  maxLength: 120,
  onRouteChanged: onRouteChanged,
  validate: folderNameProblem,
);

/// A breadcrumb for display.
typedef Crumb = ({String label, String path});

/// Breadcrumbs as people read them: inside the phone's storage from
/// 「手机存储」, inside the home folder from 「主目录」, else from the root.
List<Crumb> displayCrumbs(DirectoryLevel level, {required bool local}) {
  final crumbs = level.crumbs;
  final storage = local ? crumbs.indexWhere((c) => c.path == phoneStorageRoot) : -1;
  final home = crumbs.indexWhere((c) => c.path == level.home);
  final (start, label) = storage >= 0
      ? (storage, appL10n.remoteDirectoryPhoneStorage)
      : (home >= 0 ? (home, appL10n.remoteDirectoryHome) : (0, appL10n.remoteDirectoryRoot));
  return [
    for (final (i, c) in crumbs.indexed)
      if (i == start)
        (label: _driveRoot.hasMatch(c.path) ? c.path : label, path: c.path)
      else if (i > start)
        (label: c.name, path: c.path),
  ];
}

/// The browser's title for [level]: its last crumb as displayed.
String levelTitle(DirectoryLevel level, {required bool local}) {
  final crumbs = displayCrumbs(level, local: local);
  return crumbs.isEmpty ? level.path : crumbs.last.label;
}

/// The full-page browser: one level of the host's folders at a time.
/// Pops with the chosen folder's path.
class DirectoryBrowserPage extends ConsumerStatefulWidget {
  const DirectoryBrowserPage({
    super.key,
    this.target,
    this.start,
    this.confirmLabel,
    this.onRouteChanged,
    this.initialLevel,
    this.initialError,
  });

  final Object? target;

  /// Folder to open first; null opens the host's home folder.
  final String? start;
  final String? confirmLabel;
  final void Function(ModalRoute<Object?> route, Route<dynamic>? nextRoute)? onRouteChanged;
  final DirectoryLevel? initialLevel;
  final Object? initialError;

  @override
  ConsumerState<DirectoryBrowserPage> createState() => _DirectoryBrowserPageState();
}

class _DirectoryBrowserPageState extends ConsumerState<DirectoryBrowserPage> {
  DirectoryLevel? _level;
  late final Object _target;
  bool get _current => mounted && _target == ref.read(_directoryTargetProvider);
  Object? _error;
  bool _busy = false;
  bool _pickingSystem = false;
  bool _showHidden = false;

  /// Folders walked through, for 「返回」 one level at a time.
  final List<String> _history = [];

  bool get _desktop => _browseLocally(ref.read(_pickerConnectionProvider), widget.start);

  @override
  void initState() {
    super.initState();
    _target = widget.target ?? ref.read(_directoryTargetProvider);
    if (widget.initialLevel != null) {
      _level = widget.initialLevel;
    } else if (widget.initialError != null) {
      _error = widget.initialError;
    } else {
      unawaited(_open(widget.start, record: false));
    }
  }

  void _toast(String text) => ScaffoldMessenger.maybeOf(context)?.showSnackBar(SnackBar(content: Text(text)));

  /// Lists [path]; keeps the current level on screen until it arrives.
  Future<void> _open(String? path, {bool record = true}) async {
    if (!_current || _busy) return;
    final conn = ref.read(_pickerConnectionProvider);
    if (conn == null || (!_desktop && !conn.hasDsh)) {
      return setState(() => _error = const DshTransportException('not connected'));
    }
    setState(() => _busy = true);
    var launchSystemPicker = false;
    try {
      final level = _desktop
          ? await ref.read(localDirectoryReaderProvider)(path)
          : await conn.client.browseDirectory(path);
      if (!_current) return;
      setState(() {
        // Typed paths and breadcrumb jumps still go up one level at a time to the drive root.
        if (_desktop && _drivePath.hasMatch(level.path)) {
          _history
            ..clear()
            ..addAll(level.crumbs.take(level.crumbs.length - 1).map((c) => c.path));
        } else if (record && _level != null && _level!.path != level.path) {
          _history.add(_level!.path);
        }
        _level = level;
        _error = null;
        _showHidden = false;
      });
    } catch (e) {
      if (!_current) return;
      if (_level == null) {
        launchSystemPicker = _canUseSystemPickerFallback(e, conn);
        setState(() => _error = e);
      } else {
        _toast(workspaceErrorText(e));
      }
    } finally {
      if (mounted) setState(() => _busy = false);
    }
    if (launchSystemPicker && mounted) unawaited(_pickWithSystem());
  }

  Future<void> _pickWithSystem() async {
    if (_pickingSystem || !_current || ref.read(_pickerConnectionProvider)?.isThisComputer != true) return;
    final navigator = Navigator.of(context);
    final title = context.l10n.remoteDirectoryPickerTitle;
    setState(() => _pickingSystem = true);
    String? path;
    try {
      path = await FilePicker.getDirectoryPath(dialogTitle: title, initialDirectory: widget.start);
    } catch (e) {
      if (_current) _toast(workspaceErrorText(e));
      return;
    } finally {
      if (mounted) setState(() => _pickingSystem = false);
    }
    if (path == null || path.isEmpty || !_current) return;
    navigator.pop(path);
  }

  Future<void> _enterPath() async {
    final navigator = Navigator.of(context);
    final path = await askFolderPath(context, confirm: widget.confirmLabel, onRouteChanged: widget.onRouteChanged);
    if (path != null && _current) navigator.pop(path);
  }

  Future<void> _back() async {
    if (_busy || _history.isEmpty) return;
    final previous = _history.removeLast();
    await _open(previous, record: false);
  }

  Future<void> _newFolder() async {
    if (!_current || _busy) return;
    final level = _level;
    final conn = ref.read(_pickerConnectionProvider);
    if (level == null || conn == null) return;
    final l10n = context.l10n;
    final name = await askFolderName(
      context,
      parentName: levelTitle(level, local: conn.isLocal),
      onRouteChanged: widget.onRouteChanged,
    );
    if (name == null || !_current) return;
    setState(() => _busy = true);
    final String created;
    try {
      if (_desktop) {
        if (name.contains(Platform.pathSeparator)) return _toast(l10n.remoteDirectoryInvalidName);
        final dir = Directory.fromUri(Directory(level.path).uri.resolveUri(Uri(pathSegments: [name])));
        final exists = await dir.exists();
        if (!_current) return;
        if (exists) return _toast(appL10n.remoteDirectoryErrExists);
        created = (await dir.create()).path;
      } else {
        created = await conn.client.createDirectory(level.path, name);
      }
    } catch (e) {
      if (!_current) return;
      final unsupported = conn.client.isOptionalEndpointAbsent(e, 'directoryPicker/createDirectory');
      _toast(
        unsupported
            ? l10n.remoteWorkspaceErrUnsupported
            : workspaceErrorText(e, fallback: l10n.remoteDirectoryErrCreate),
      );
      return;
    } finally {
      if (mounted) setState(() => _busy = false);
    }
    if (_current) await _open(created);
  }

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final conn = ref.watch(_pickerConnectionProvider);
    final local = conn?.isLocal ?? true;
    if (_target != ref.watch(_directoryTargetProvider)) {
      return AppPage(
        title: l10n.remoteDirectoryPickerTitle,
        slivers: const [SliverToBoxAdapter(child: FeatureOffline())],
      );
    }
    final level = _level;
    final title = level == null ? l10n.remoteDirectoryPickerTitle : levelTitle(level, local: local);
    final confirmLabel = widget.confirmLabel ?? l10n.remoteDirectoryChoose;
    final canCreate =
        conn != null &&
        level != null &&
        (_desktop || conn.client.canCreateDirectories) &&
        (conn.kind != HostKind.relay || level.canCreateDirectory);

    final Widget body;
    if (level == null && _error != null) {
      final unavailable = _isPickerUnavailable(_error);
      final systemPicker = _canUseSystemPickerFallback(_error, conn);
      body = FeatureMessage(
        icon: AppIcons.noFolder,
        title: workspaceErrorText(_error!),
        action: systemPicker
            ? (l10n.remoteDirectorySystemPicker, () => unawaited(_pickWithSystem()))
            : unavailable
            ? (l10n.remoteDirectoryEnterPath, () => unawaited(_enterPath()))
            : (l10n.commonRetry, () => _open(widget.start, record: false)),
      );
    } else if (level == null) {
      body = const QuietSpinner();
    } else {
      body = _LevelList(
        level: level,
        local: local,
        showHidden: _showHidden,
        onOpen: (path) => unawaited(_open(path)),
        onToggleHidden: () => setState(() => _showHidden = !_showHidden),
      );
    }

    final page = AppPage(
      // A new level starts at the top, its rows rising in again.
      key: ValueKey(level?.path),
      title: title,
      actions: [
        if (canCreate)
          GlassIconButton(
            icon: AppIcons.newFolder,
            tooltip: l10n.remoteDirectoryNewFolder,
            onPressed: _busy ? null : _newFolder,
          ),
      ],
      slivers: [
        SliverList.list(
          children: [
            if (level != null)
              BreadcrumbRow(
                crumbs: displayCrumbs(level, local: local),
                onTap: (path) {
                  if (path != level.path) unawaited(_open(path));
                },
              ),
            body,
            const SizedBox(height: FormBottomBar.height),
          ],
        ),
      ],
    );

    return PopScope(
      canPop: _history.isEmpty,
      onPopInvokedWithResult: (didPop, _) {
        if (!didPop) unawaited(_back());
      },
      child: Stack(
        children: [
          page,
          Positioned(
            left: 0,
            right: 0,
            bottom: 0,
            child: FormBottomBar(
              child: FilledButton(
                onPressed: level == null || _busy
                    ? null
                    : () {
                        if (_current) Navigator.of(context).pop(level.path);
                      },
                child: Text(
                  level == null ? confirmLabel : l10n.remoteDirectoryConfirmFolder(confirmLabel, title),
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _LevelList extends StatelessWidget {
  const _LevelList({
    required this.level,
    required this.local,
    required this.showHidden,
    required this.onOpen,
    required this.onToggleHidden,
  });

  final DirectoryLevel level;
  final bool local;
  final bool showHidden;
  final ValueChanged<String> onOpen;
  final VoidCallback onToggleHidden;

  @override
  Widget build(BuildContext context) {
    final l10n = context.l10n;
    final hidden = level.entries.where((e) => e.hidden).length;
    final shown = [
      for (final e in level.entries)
        if (showHidden || !e.hidden) e,
    ];
    final colors = DshColors.of(context);
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        if (shown.isEmpty)
          FeatureMessage(icon: AppIcons.folderOpen, title: l10n.remoteDirectoryNoSubfolders)
        else
          ListPageCard(
            children: [
              for (final (i, e) in shown.indexed)
                FadeSlideIn(
                  index: i,
                  child: ListPageRow(
                    icon: AppIcons.folder,
                    iconColor: e.hidden ? colors.textTertiary : null,
                    title: e.name,
                    onTap: () => onOpen(e.path),
                  ),
                ),
            ],
          ),
        if (hidden > 0)
          Align(
            alignment: Alignment.centerLeft,
            child: Padding(
              padding: const EdgeInsets.fromLTRB(12, 4, 12, 0),
              child: TextButton(
                onPressed: onToggleHidden,
                style: TextButton.styleFrom(
                  foregroundColor: colors.textTertiary,
                  textStyle: theme.textTheme.bodySmall,
                  padding: const EdgeInsets.symmetric(horizontal: 12),
                ),
                child: Text(showHidden ? l10n.remoteDirectoryHideHidden : l10n.remoteDirectoryShowHidden(hidden)),
              ),
            ),
          ),
        if (level.truncated) FeatureNote(l10n.remoteDirectoryTruncated),
      ],
    );
  }
}

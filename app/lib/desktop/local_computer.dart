// This computer's own agent host and gateway for the desktop app (docs/design/desktop.md):
// installed and started from the files the app carries, with no shell, and followed through its
// gateway.

import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:dsh_client/dsh_client.dart';
import 'package:flutter/foundation.dart' show debugPrint;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_riverpod/misc.dart' show Override;

import '../l10n/l10n.dart' show appL10n;
import '../remote/ssh/agent_host_package.dart';
import '../state/agent_host_state.dart' show agentHostPackageProvider;
import '../state/app_info.dart';
import '../state/connection_state.dart' show HostConnection, thisHostAgentsConnectionProvider, thisHostPlaceProvider;
import '../state/draft_store.dart';
import '../state/hosts_state.dart' show HostKind, HostRef, defaultHostProvider;
import 'dsh_presence.dart';
import 'this_computer.dart';
import 'window.dart';
import 'windows_firewall.dart';

enum LocalHostFailure { noNode, oldNode, failed }

class LocalHostException implements Exception {
  const LocalHostException(this.kind, [this.detail]);

  final LocalHostFailure kind;

  /// The Node version found for [LocalHostFailure.oldNode], else what the host printed.
  final String? detail;

  @override
  String toString() => 'LocalHostException(${kind.name}): $detail';
}

/// Where things are on this computer; tests give a temporary home.
class LocalHostPlace {
  const LocalHostPlace({required this.home, this.exeDir, this.bundledNode, this.dataRoot, this.environment = const {}});

  /// Where `.dsh-go` is.
  final Directory home;
  final Directory? exeDir;

  String? get bundledRustHost {
    final external = environment['DSH_GO_RUST_HOST'];
    if (external != null && File(external).existsSync()) return File(external).absolute.path;
    final dir = exeDir ?? File(Platform.resolvedExecutable).parent;
    final name = Platform.isWindows ? 'dsh-agent-host.exe' : 'dsh-agent-host';
    final bundled = File('${dir.path}/data/host/$name');
    return bundled.existsSync() ? bundled.path : null;
  }

  /// The Node that ships with the app (`<exe dir>/data/node/node`), when it is there.
  final String? bundledNode;

  /// Overrides `<home>/.dsh-go/agents`, as `--data` does.
  final Directory? dataRoot;

  /// Added to what the host's processes get; `HOME` and `USERPROFILE` always point at [home].
  final Map<String, String> environment;

  Directory get root => Directory('${home.path}/.dsh-go');
  Directory get data => dataRoot ?? Directory('${root.path}/agents');

  static LocalHostPlace ofThisComputer() {
    final env = Platform.environment;
    final home = Directory(env['USERPROFILE'] ?? env['HOME'] ?? '.');
    final exe = File(Platform.resolvedExecutable).parent.path;
    final node = File('$exe/data/node/${Platform.isWindows ? 'node.exe' : 'node'}');
    return LocalHostPlace(
      home: home,
      bundledNode: node.existsSync() ? node.path : null,
      environment: {'DSH_GO_RUST_HOST': ?env['DSH_GO_RUST_HOST']},
    );
  }
}

/// The agent host of this computer.
class LocalHost {
  LocalHost({
    required this.place,
    required this.loadPackage,
    this.packageId,
    this.probeAttempts = 3,
    this.enableHostTray = true,
    this.uiExecutable,
  });

  final LocalHostPlace place;
  final Future<AgentHostPackage> Function() loadPackage;

  /// When set, lets [ensure] skip loading the bundled asset package once an equal or newer version is already installed.
  final String? packageId;
  final int probeAttempts;
  final bool enableHostTray;
  final String? uiExecutable;
  int _ensureEpoch = 0;
  String? _rustProgram;
  String? _engine;
  ({AgentHostPlace host, String program})? _started;

  String? _discoveredProgram;
  String? get program => _engine == 'node' ? _started?.program ?? _discoveredProgram : _rustProgram;
  bool get _stopped => _engine != 'node' && File('${place.data.path}/stopped.json').existsSync();
  bool hostOwnsTray = false;
  String? _pendingTrayAction;
  bool? _autoStart;

  String _entry(AgentHostInstalled installed) =>
      '${place.root.path}/host/versions/${installed.hash}/bin/dsh-go-agents.js';

  /// A bundled Rust binary needs neither Node nor the JS package installer.
  Future<AgentHostPlace> ensure({bool reconnect = false}) async {
    final epoch = ++_ensureEpoch;
    final rust = place.bundledRustHost;
    _engine = rust == null ? 'node' : 'probing';
    _rustProgram = null;
    _discoveredProgram = null;
    hostOwnsTray = false;
    _pendingTrayAction = null;
    _autoStart = null;
    if (rust != null) {
      _started = null;
      return _ensureRust(rust, reconnect);
    }
    final (initialInstalled, running) = await (_installed(), _running()).wait;
    _checkEpoch(epoch);
    var installed = initialInstalled;
    if (running == null || running.port != _started?.host.port || running.token != _started?.host.token) {
      _started = null;
    }
    final repair =
        running == null &&
        installed != null &&
        (!await File(_entry(installed)).exists() || !await File('${place.root.path}/host/run.mjs').exists());
    final needsPackage =
        repair || installed == null || packageId == null || AgentHostPackage.isVersionNewer(packageId!, installed.id);
    String? node;
    if (needsPackage) {
      final package = await loadPackage();
      final newer =
          installed == null ||
          installed.hash != package.hash && installed.failed != package.hash && package.isNewerThan(installed.id);
      if (repair || newer) {
        node = await _findNode();
        _checkEpoch(epoch);
        await _install(node, package);
        installed =
            await _installed() ?? (throw const LocalHostException(LocalHostFailure.failed, 'nothing installed'));
      }
    }
    _checkEpoch(epoch);
    if (running != null) return running;
    node ??= await _findNode();
    _checkEpoch(epoch);
    final printed = await _runHost(node, [_entry(installed), 'start', '--json', ..._data], const Duration(seconds: 75));
    _checkEpoch(epoch);
    final lines = const LineSplitter().convert(printed.trim());
    final started = AgentHostPlace.parse(lines.isEmpty ? null : lines.last);
    if (started == null || await _answers(started) == null) {
      throw LocalHostException(LocalHostFailure.failed, printed);
    }
    _checkEpoch(epoch);
    _started = (host: started, program: node);
    return started;
  }

  Future<AgentHostPlace> _ensureRust(String rust, bool reconnect) async {
    final epoch = _ensureEpoch;
    final running = await _running(rust: rust);
    _checkEpoch(epoch);
    final found = running ?? await _startRust(rust, reconnect, epoch);
    _checkEpoch(epoch);
    if (uiExecutable == null) return found;
    final tray = hostOwnsTray;
    hostOwnsTray = false;
    final menu = _engine == 'rust' ? await DesktopWindow.instance.hostTrayMenu() : null;
    _checkEpoch(epoch);
    final connection = _loopback(found);
    try {
      final response = await connection.postJson('/dsh-go/v1/host', {
        'action': 'register-ui',
        if (menu case final trayMenu?) ...{'exe': uiExecutable, 'trayMenu': trayMenu} else 'executable': uiExecutable,
      });
      _checkEpoch(epoch);
      if (response.statusCode >= 200 && response.statusCode < 300) {
        if (response.text.isEmpty) {
          hostOwnsTray = tray;
        } else {
          final status = _hostStatus(response.text, rust);
          if (status['pendingTrayAction'] case String action when action.isNotEmpty) _pendingTrayAction = action;
        }
      } else if (_engine != 'node' || !const {404, 405, 501}.contains(response.statusCode)) {
        throw DshHttpException(response.statusCode, 'register-ui failed');
      }
    } finally {
      connection.close();
    }
    return found;
  }

  Future<AgentHostPlace> _startRust(String rust, bool reconnect, int epoch) async {
    await place.root.create(recursive: true);
    _checkEpoch(epoch);
    // A stop may have landed while probing a stale endpoint.
    if (reconnect && _stopped) throw const LocalHostException(LocalHostFailure.failed, 'Host stopped');
    final printed = await _runHost(rust, [
      'start',
      '--json',
      ..._data,
      if (reconnect) '--reconnect',
      enableHostTray ? '--tray' : '--no-tray',
      if (uiExecutable != null) ...['--launch-ui', uiExecutable!],
    ], const Duration(seconds: 75));
    _checkEpoch(epoch);
    final started = _endpoint(printed);
    if (started == null || await _answers(started, rust: rust) == null) {
      throw const LocalHostException(LocalHostFailure.failed, 'Rust host did not return a live endpoint');
    }
    return started;
  }

  static AgentHostPlace? _endpoint(String? text) {
    if (text == null) return null;
    try {
      if (jsonDecode(text) case {'port': int port, 'token': String token}
          when port > 0 && port <= 65535 && token.isNotEmpty) {
        return AgentHostPlace(port: port, token: token);
      }
    } on FormatException {
      return null;
    }
    return AgentHostPlace.parse(text);
  }

  void _checkEpoch(int epoch) {
    if (epoch != _ensureEpoch) throw StateError('host discovery superseded');
  }

  Map<String, dynamic> _hostStatus(String text, String rust) {
    final Object? status;
    try {
      status = jsonDecode(text);
    } on FormatException {
      throw const DshProtocolException('invalid Rust host status');
    }
    if (status is! Map<String, dynamic> ||
        status['engine'] != 'rust' ||
        status['trayOwned'] is! bool ||
        status['v'] is! int ||
        status['v'] != 1 ||
        status['version'] is! String ||
        (status['version'] as String).trim().isEmpty) {
      throw const DshProtocolException('invalid Rust host status');
    }
    _engine = 'rust';
    final executable = status['executable'] ?? status['program'];
    _rustProgram = matchingRustProgram(rust, executable);
    if (status.containsKey('program') && matchingRustProgram(rust, status['program']) == null) {
      _rustProgram = null;
    }
    hostOwnsTray = status['trayOwned'] as bool;
    if (status['autostart'] case {'on': bool on}) _autoStart = on;
    return status;
  }

  static DshConnection _loopback(AgentHostPlace found) =>
      found.connection(Uri(scheme: 'http', host: '127.0.0.1', port: found.port));

  /// Tells this computer's host to stop (and stops `run.mjs` retries), waiting briefly for it to exit.
  Future<void> stop({Duration timeout = const Duration(milliseconds: 1500)}) async {
    _ensureEpoch++;
    final deadline = DateTime.now().add(timeout);
    if (await _installed() != null) {
      try {
        await File('${place.root.path}/host/stop').writeAsString('');
      } on FileSystemException {
        // Best-effort marker: quitting must never fail if the host directory is unavailable.
      }
    }
    final hostFile = File('${place.data.path}/host.json');
    final found = _endpoint(await _read(hostFile));
    if (found == null) return;
    final uri = Uri(scheme: 'http', host: '127.0.0.1', port: found.port);
    Duration left() {
      final remaining = deadline.difference(DateTime.now());
      return remaining <= Duration.zero ? Duration.zero : remaining;
    }

    final connection = found.connection(uri);
    var wait = false;
    try {
      final minRequest = timeout < const Duration(milliseconds: 300) ? timeout : const Duration(milliseconds: 300);
      final budget = left();
      final requestTimeout = budget < minRequest ? minRequest : budget;
      if (requestTimeout <= Duration.zero) return;
      final response = await connection.postJson('/dsh-go/v1/agent-host', const {
        'action': 'stop',
      }, timeout: requestTimeout);
      wait = response.statusCode == 200 || response.statusCode == 503;
    } on DshException {
      return;
    } finally {
      // Close the stop request socket immediately so keep-alive never delays server.close().
      connection.close();
    }
    if (!wait) return;
    while (left() > Duration.zero) {
      await Future<void>.delayed(const Duration(milliseconds: 100));
      final current = _endpoint(await _read(hostFile));
      if (current == null || current.port != found.port || current.token != found.token) return;
      final remaining = left();
      if (remaining == Duration.zero) return;
      final probe = found.connection(uri);
      try {
        final pingBudget = remaining < const Duration(milliseconds: 500)
            ? remaining
            : const Duration(milliseconds: 500);
        await probe.agentHostPing(timeout: pingBudget);
      } on DshTransportException {
        return;
      } on DshHttpException catch (error) {
        if (error.statusCode != 503) return;
      } on DshException {
        return;
      } finally {
        probe.close();
      }
    }
  }

  List<String> get _data => place.dataRoot == null ? const [] : ['--data', place.dataRoot!.path];

  Future<AgentHostInstalled?> _installed() async =>
      AgentHostInstalled.parse(await _read(File('${place.root.path}/host/state.json')));

  /// `host.json` outlives a crash: the host counts only when it answers.
  Future<AgentHostPlace?> _running({String? rust}) async {
    final epoch = _ensureEpoch;
    final text = await _read(File('${place.data.path}/host.json'));
    _checkEpoch(epoch);
    final found = rust == null ? AgentHostPlace.parse(text) : _endpoint(text);
    if (found == null || await _answers(found, rust: rust) == null) return null;
    _checkEpoch(epoch);
    if (_engine == 'node') _discoveredProgram = _parseProgram(text) ?? (rust == null ? place.bundledNode : null);
    return found;
  }

  static String? _parseProgram(String? text) {
    if (text == null || text.isEmpty) return null;
    try {
      final json = jsonDecode(text);
      if (json is Map && json['program'] is String && (json['program'] as String).isNotEmpty) {
        return json['program'] as String;
      }
    } on FormatException {
      // Ignore malformed host.json; AgentHostPlace.parse already validated the host entry.
    }
    return null;
  }

  Future<AgentHostPlace?> _answers(AgentHostPlace found, {String? rust}) async {
    final epoch = _ensureEpoch;
    final connection = _loopback(found);
    try {
      for (var attempt = 0; ; attempt++) {
        try {
          if (rust != null) {
            final response = await connection.get('/dsh-go/v1/host', timeout: const Duration(seconds: 10));
            _checkEpoch(epoch);
            if (response.statusCode == 200) {
              _hostStatus(response.text, rust);
              return found;
            }
            // An older Node host may already be serving this data directory.
            if (!const {404, 405, 501}.contains(response.statusCode)) {
              throw DshHttpException(response.statusCode, 'host status failed');
            }
          }
          await connection.agentHostPing();
          _checkEpoch(epoch);
          _engine = 'node';
          return found;
        } on DshException catch (error) {
          // Changing over (not there yet, or closing) is given a moment; anything else is no.
          final between = error is DshTransportException || error is DshHttpException && error.statusCode == 503;
          if (!between || attempt + 1 >= probeAttempts) return null;
          await Future<void>.delayed(const Duration(seconds: 1));
        }
      }
    } finally {
      connection.close();
    }
  }

  static Future<String?> _read(File file) async {
    try {
      return await file.readAsString();
    } on FileSystemException {
      return null;
    }
  }

  /// Unpacks [package] beside what is installed and lets it install itself. Nothing is deleted
  /// here: the host tidies its own folder.
  Future<void> _install(String node, AgentHostPackage package) async {
    final name = 'incoming-${Random.secure().nextInt(1 << 32).toRadixString(16).padLeft(8, '0')}';
    final target = Directory('${place.root.path}/$name');
    for (final MapEntry(:key, :value) in package.files.entries) {
      final file = File('${target.path}/$key');
      await file.parent.create(recursive: true);
      await file.writeAsBytes(value);
    }
    await _runHost(node, [
      '${target.path}/bin/dsh-go-agents.js',
      'update',
      '--id',
      package.id,
      ..._data,
    ], const Duration(minutes: 2));
  }

  Future<String> _runHost(String program, List<String> args, Duration timeout) async {
    final result = await Process.run(
      program,
      args,
      workingDirectory: place.root.path,
      environment: {...place.environment, 'HOME': place.home.path, 'USERPROFILE': place.home.path},
      stdoutEncoding: utf8,
      stderrEncoding: utf8,
    ).timeout(timeout);
    if (result.exitCode != 0) {
      // Rust reserves stdout for the authenticated endpoint, even if startup fails.
      final output = args.first == 'start'
          ? 'exit ${result.exitCode}: ${result.stderr}'
          : '${result.stdout}${result.stderr}';
      throw LocalHostException(LocalHostFailure.failed, output.trim());
    }
    return result.stdout as String;
  }

  /// The Node that comes with the app, else `node` 22 or newer on PATH.
  Future<String> _findNode() async {
    await place.root.create(recursive: true);
    final candidates = [?place.bundledNode, 'node'];
    String? old;
    for (final candidate in candidates) {
      try {
        final result = await Process.run(
          candidate,
          ['-p', 'JSON.stringify([process.versions.node, process.execPath])'],
          stdoutEncoding: utf8,
          stderrEncoding: utf8,
        );
        if (result.exitCode != 0) continue;
        final [String version, String program] = jsonDecode(result.stdout as String) as List;
        if ((int.tryParse(version.split('.').first) ?? 0) >= 22) return program;
        old = version;
      } on ProcessException {
        continue;
      }
    }
    throw old == null
        ? const LocalHostException(LocalHostFailure.noNode)
        : LocalHostException(LocalHostFailure.oldNode, old);
  }
}

/// Calls [onState] for each gateway state [connection] watches (an SSE stream) until it ends.
Future<void> watchGateway(
  DshConnection connection,
  void Function(GatewayState state) onState, {
  void Function(void Function() cancel)? onCancel,
}) async {
  // Disable gzip on SSE so servers/proxies flush each event immediately instead of buffering inside a compressor.
  final client = HttpClient()..autoUncompress = false;
  onCancel?.call(() => client.close(force: true));
  try {
    final request = await client.getUrl(connection.resolve('/dsh-go/v1/gateway', const {'watch': '1'}));
    request.headers.set('Cookie', connection.cookie!.header);
    request.headers.set('Accept', 'text/event-stream');
    request.headers.set(HttpHeaders.acceptEncodingHeader, 'identity');
    final response = await request.close();
    if (response.statusCode != 200) throw HttpException('watch answered ${response.statusCode}');
    final data = StringBuffer();
    await for (final line in response.transform(utf8.decoder).transform(const LineSplitter())) {
      if (line.startsWith('data:')) {
        data.write(line.substring(5).trimLeft());
      } else if (line.isEmpty && data.isNotEmpty) {
        final json = jsonDecode(data.toString());
        data.clear();
        if (json is Map<String, Object?>) onState(GatewayState.fromJson(json));
      }
    }
  } finally {
    client.close(force: true);
  }
}

final localHostPlaceProvider = Provider<LocalHostPlace>((ref) => LocalHostPlace.ofThisComputer());

final localHostProvider = Provider<LocalHost>(
  (ref) => LocalHost(
    place: ref.watch(localHostPlaceProvider),
    loadPackage: () => ref.read(agentHostPackageProvider.future),
    packageId: AppInfo.version,
    uiExecutable: Platform.resolvedExecutable,
  ),
);

/// How long to wait before looking for the host again after its watch ended.
final localComputerRetryProvider = Provider<Duration>((ref) => const Duration(seconds: 2));

class LocalComputerController extends ThisComputerController {
  LocalComputerController({this.window});
  final DesktopWindow? window;
  int _round = 0;
  int _ups = 0;
  Future<void>? _stopping;
  DshConnection? _connection;
  void Function()? _cancelWatch;
  AgentHostPlace? _place;
  Completer<AgentHostPlace> _placed = Completer<AgentHostPlace>();

  @override
  ThisComputer build() {
    ref.onDispose(() {
      _round++;
      _disconnect();
      _failPlace(StateError('Host disposed'));
    });
    unawaited(_run(++_round));
    return const ThisComputer();
  }

  /// The connection to the host that is up now, else null.
  DshConnection? get connection => _connection;

  /// Which run of the host this is (it changes whenever the host comes up again, even on its old port), else null.
  String? get hostKey => _place == null ? null : '$_round/$_ups';

  /// Where the host is, once it is up: for the link of this computer.
  Future<AgentHostPlace> place() => _place != null ? Future.value(_place) : _placed.future;

  bool _current(int round) => ref.mounted && _stopping == null && round == _round;

  void _disconnect() {
    _cancelWatch?.call();
    _cancelWatch = null;
    _connection?.close();
    _connection = null;
    _place = null;
    if (_placed.isCompleted) _placed = Completer<AgentHostPlace>();
  }

  void _failPlace(Object error) {
    // Failure may precede the first call to place(). Late callers still see it.
    _placed.future.ignore();
    _placed.completeError(error);
  }

  /// Stops watching and shuts down this computer's host so quitting leaves no orphan process behind.
  Future<void> stopForQuit() => _stopping ??= _stopForQuit();

  Future<void> _stopForQuit() async {
    _round++;
    _disconnect();
    _failPlace(const LocalHostException(LocalHostFailure.failed, 'Host stopped'));
    if (ref.mounted) {
      await ref.read(localHostProvider).stop();
    }
  }

  @override
  Future<void> retry() {
    if (_stopping != null) return Future.value();
    _disconnect();
    state = const ThisComputer();
    return _run(++_round);
  }

  Future<String?> _trayRequest(DshConnection connection, String action, [Map<String, String>? menu]) async {
    if (!identical(connection, _connection)) return null;
    try {
      final response = await connection.postJson('/dsh-go/v1/host', {'action': action, 'trayMenu': ?menu});
      if (!identical(connection, _connection) || const {400, 404}.contains(response.statusCode)) return null;
      if (response.statusCode < 200 || response.statusCode >= 300) {
        throw DshHttpException(response.statusCode, '$action failed');
      }
      if (menu == null && response.text.isNotEmpty) {
        if (jsonDecode(response.text) case {'action': String value}) return value;
      }
    } on Object catch (error) {
      if (identical(connection, _connection)) debugPrint('Host tray $action: $error');
    }
    return null;
  }

  Future<bool> _autoStart(DshConnection connection, bool? on) async {
    const path = '/dsh-go/v1/host';
    final response = on == null
        ? await connection.get(path)
        : await connection.postJson(path, {'action': 'autostart', 'on': on});
    if (!identical(connection, _connection)) throw StateError('Host connection changed');
    if (response.statusCode < 200 || response.statusCode >= 300) {
      throw DshHttpException(response.statusCode, 'autostart failed');
    }
    if (jsonDecode(response.text) case {'autostart': {'on': bool enabled}}) return enabled;
    throw const DshProtocolException('invalid host autostart status');
  }

  Future<void> _setHostTray(LocalHost host, DshConnection? connection) async {
    final owner = host.hostOwnsTray ? connection : null;
    await window?.setHostTray(
      owner != null,
      runnerAutoStart: host._engine == 'node',
      initialAutoStart: host._autoStart,
      hostAutoStart: host._engine == 'rust' && connection != null ? (on) => _autoStart(connection, on) : null,
      flushDrafts: () => ref.read(draftStoreProvider.notifier).flush(),
      uiExiting: owner == null || host._engine != 'rust'
          ? null
          : () async {
              if (owner != _connection) return;
              await owner.postJson('/dsh-go/v1/host', {
                'action': 'ui-exiting',
                'pid': pid,
              }, timeout: DesktopWindow.uiExitTimeout);
            },
      updateMenu: owner == null ? null : (menu) => _trayRequest(owner, 'tray-menu', menu),
      takeAction: owner == null ? null : () => _trayRequest(owner, 'take-tray-action'),
    );
  }

  Future<void> _run(int round) async {
    var announced = false;
    while (_current(round)) {
      final host = ref.read(localHostProvider);
      try {
        if (announced && host._stopped) {
          throw const LocalHostException(LocalHostFailure.failed, 'Host stopped');
        }
        final found = await host.ensure(reconnect: announced);
        if (!_current(round)) return;
        final connection = _connection = found.connection(Uri(scheme: 'http', host: '127.0.0.1', port: found.port));
        await _setHostTray(host, connection);
        if (!_current(round) || !identical(connection, _connection)) return;
        if (host._pendingTrayAction case final action?) window?.handleHostTrayAction(action);
        _place = found;
        _ups++;
        if (!_placed.isCompleted) _placed.complete(found);
        // The SSE watch sends the current gateway state immediately as its first event.
        final epoch = _ups;
        await watchGateway(
          connection,
          (next) {
            if (!_current(round) || !identical(connection, _connection)) return;
            announced = true;
            state = ThisComputer(phase: ThisComputerPhase.ready, gateway: next, hostEpoch: epoch);
          },
          onCancel: (cancel) {
            if (_current(round)) {
              _cancelWatch = cancel;
            } else {
              cancel();
            }
          },
        );
        if (!_current(round)) return;
        if (host._stopped) throw const LocalHostException(LocalHostFailure.failed, 'Host stopped');
        if (!announced) throw const HttpException('watch closed before initial state');
      } on Object catch (error) {
        if (!_current(round)) return;
        // Either a Rust host or an already running Node host can reject register-ui.
        final rejected =
            error is DshHttpException &&
            (error.statusCode >= 400 && error.statusCode < 500 && !const {408, 429}.contains(error.statusCode) ||
                error.statusCode == 501);
        final stopped = host._stopped;
        if (!announced || rejected || stopped) {
          _disconnect();
          _failPlace(error);
          // explicit_stop publishes stopped.json before SSE closes. Never turn a
          // hidden UI into a replacement tray or reconnect it after native Quit.
          final desktop = window;
          if (stopped && desktop != null && await desktop.hiddenWithHostTray()) {
            if (!_current(round)) return;
            _stopping = desktop.exitAfterHostStop();
            await _stopping;
            return;
          }
          if (!_current(round)) return;
          host.hostOwnsTray = false;
          await _setHostTray(host, null);
          if (!_current(round)) return;
          state = ThisComputer(phase: ThisComputerPhase.failed, error: error);
          return;
        }
      }
      // The host went away or the watch ended: look for it again, which starts it when it is gone.
      if (!_current(round)) return;
      _disconnect();
      state = const ThisComputer();
      await Future<void>.delayed(ref.read(localComputerRetryProvider));
    }
  }

  Future<void> _do(String action, {String? link, String? name, String? id}) async {
    final connection = _connection ?? (throw StateError('the host is not up'));
    final gateway = await connection.gatewayDo(action, link: link, name: name, id: id);
    if (!ref.mounted || !identical(connection, _connection)) return;
    state = ThisComputer(phase: ThisComputerPhase.ready, gateway: gateway, hostEpoch: _ups);
  }

  @override
  Future<void> pair() => _do('pair');

  @override
  Future<void> cancelPairing() => _do('cancel');

  @override
  Future<void> join(String link) => _do('join', link: link);

  @override
  Future<void> rename(String name) => _do('rename', name: name);

  @override
  Future<void> remove(String deviceId) => _do('remove', id: deviceId);

  @override
  Future<WindowsFirewallResult> allowFirewall() async {
    final host = ref.read(localHostProvider);
    final program = host.program;
    final connection = _connection;
    // A null native argument selects Node, so never send one during Rust discovery.
    if (connection == null || (host._engine == 'rust' || host._engine == 'probing') && program == null) {
      return const WindowsFirewallResult(
        outcome: WindowsFirewallOutcome.failed,
        code: 'invalid_program',
        message: 'Restart the host from this installation before allowing it through the firewall.',
      );
    }
    if (program == null) return const WindowsFirewallResult.unavailable();
    final result = await ref.read(windowsFirewallProvider).allowHost(program: program);
    if (result.isAllowed && ref.mounted && identical(connection, _connection)) {
      await _do('firewall');
    }
    return result;
  }

  @override
  Future<void> refreshFirewall() async {
    if (_connection != null) await _do('firewall');
  }
}

final localComputerProvider = NotifierProvider<LocalComputerController, ThisComputer>(LocalComputerController.new);

/// The DSH of this computer as its host tells it. Read again whenever the host is another one.
class LocalDshPresence extends DshPresenceController {
  String? _host;
  int _looks = 0;
  Timer? _poll;

  LocalComputerController get _computer => ref.read(thisComputerProvider.notifier) as LocalComputerController;

  void _cancelPoll() {
    _poll?.cancel();
    _poll = null;
  }

  @override
  Future<DshPresence?> build() async {
    _cancelPoll();
    ref.onDispose(_cancelPoll);
    ref.listen(thisComputerProvider, (_, _) {
      if (_computer.hostKey != _host) ref.invalidateSelf();
    });
    final computer = ref.watch(thisComputerProvider.select((c) => c.phase));
    final connection = computer == ThisComputerPhase.ready ? _computer.connection : null;
    if (_host != _computer.hostKey) _looks = 0;
    _host = _computer.hostKey;
    if (connection == null) return null;
    final found = DshPresence.fromComputer(await connection.dshOnComputer());
    if (!_current(connection)) return null;
    // The connection to this computer starts DSH by itself, which this does not see happen: look again for a while.
    if ((found.installed || found.running) && !found.usable && _looks++ < 20) {
      _poll = Timer(const Duration(seconds: 3), ref.invalidateSelf);
    }
    return found;
  }

  bool _current(DshConnection connection) => ref.mounted && identical(connection, _computer.connection);

  @override
  Future<void> start() => _do((connection) => connection.startDshOnComputer());

  @override
  Future<void> install() => _do((connection) => connection.installDshOnComputer());

  /// A refusal or a failure is kept as the error of the state, beside what was known before.
  Future<void> _do(Future<DshOnComputer> Function(DshConnection connection) action) async {
    final connection = _computer.connection;
    if (connection == null) return;
    try {
      final found = await action(connection);
      if (!_current(connection)) return;
      if (found.usable) _cancelPoll();
      state = AsyncData(DshPresence.fromComputer(found));
    } on Object catch (error, stack) {
      if (_current(connection)) state = AsyncError<DshPresence?>(error, stack);
    }
  }
}

/// What the desktop app puts over the providers so that this computer is a host of the app, and
/// the one it starts on.
List<Override> thisComputerOverrides({DesktopWindow? window}) => [
  defaultHostProvider.overrideWithValue(HostRef.thisComputer),
  thisComputerProvider.overrideWith(() => LocalComputerController(window: window)),
  dshPresenceProvider.overrideWith(LocalDshPresence.new),
  thisHostPlaceProvider.overrideWith((ref) {
    // Replace the failed link on manual retry, not during transient reconnects.
    ref.watch(thisComputerProvider.select((s) => s.phase == ThisComputerPhase.failed));
    final controller = ref.read(thisComputerProvider.notifier) as LocalComputerController;
    return () => controller.place();
  }),
  thisHostAgentsConnectionProvider.overrideWith((ref) {
    final (phase, _) = ref.watch(thisComputerProvider.select((c) => (c.phase, c.hostEpoch)));
    final controller = ref.read(thisComputerProvider.notifier) as LocalComputerController;
    final connection = phase == ThisComputerPhase.ready ? controller.connection : null;
    if (connection == null) return null;
    // The controller owns and closes `connection`; this wrapper only carries agent-host HTTP/WS calls.
    return HostConnection(
      client: DshClient(connection),
      label: ref.read(thisComputerProvider).gateway?.name ?? appL10n.desktopThisComputer,
      kind: HostKind.computer,
      hostId: HostRef.thisComputer.id,
      isLocal: false,
      hasDsh: false,
    );
  }),
];

// The link to a computer, over a stand-in for its host (an HTTP server) and for the way to it.

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:dsh_app/desktop/platform.dart';
import 'package:dsh_app/remote/computer/computer_link.dart';
import 'package:dsh_app/remote/computer/unified_computer_link.dart';
import 'package:dsh_app/remote/computer/computer_road.dart';
import 'package:dsh_app/remote/link_status.dart';
import 'package:dsh_app/state/agent_backend_state.dart';
import 'package:dsh_app/state/agent_known_state.dart';
import 'package:dsh_app/state/computers_state.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/hive_state.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_app/state/settings_state.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:dsh_remote/dsh_remote.dart' show GatewayException;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

/// The routes of a computer's host that the link uses.
class _Host {
  _Host._(this.server);

  final HttpServer server;
  Map<String, Object?> dsh = {'v': 1, 'installed': false};
  Map<String, Object?> started = {'v': 1, 'installed': true, 'running': true, 'port': 4000, 'token': 'dsh-token'};
  int installs = 0;
  int hostAnswers = 200;
  int dshMuxStatus = 404;
  Completer<void>? blockDshProbe;
  Completer<void>? blockDshStart;
  bool dropDshStartSocket = false;
  final seen = <String>[];
  final dshStartEntered = Completer<void>();

  static Future<_Host> start() async {
    final host = _Host._(await HttpServer.bind(InternetAddress.loopbackIPv4, 0));
    host.server.listen((request) async {
      final path = request.uri.path;
      host.seen.add('${request.method} $path');
      final payload = await utf8.decoder.bind(request).join();
      Object? body;
      var status = 200;
      if (path == '/dsh-go/v1/agent-host') {
        status = host.hostAnswers;
        body = {'v': 1, 'version': '2.1.0', 'build': 'abc'};
      } else if (path == '/dsh-go/v1/dsh') {
        if (request.method == 'POST') {
          if (jsonDecode(payload)['action'] == 'install') host.installs++;
          if (!host.dshStartEntered.isCompleted) host.dshStartEntered.complete();
          if (host.dropDshStartSocket) {
            final socket = await request.response.detachSocket(writeHeaders: false);
            socket.destroy();
            return;
          }
          if (host.blockDshStart case final gate?) await gate.future;
          host.dsh = host.started;
        }
        body = host.dsh;
        if (request.method == 'GET') await host.blockDshProbe?.future;
      } else {
        status = host.dshMuxStatus;
        if (status == 401) host.dshMuxStatus = 404;
      }
      request.response
        ..statusCode = status
        ..headers.contentType = ContentType.json
        ..write(jsonEncode(body ?? {}));
      await request.response.close();
    });
    return host;
  }

  Uri get uri => Uri(scheme: 'http', host: '127.0.0.1', port: server.port);
}

class _Road extends GatewayRoad {
  _Road(this.host) : super(() => throw StateError('unused'));

  final _Host host;
  final failures = <Object>[];
  var connects = 0;
  var agentDrops = 0;
  var dshDrops = 0;
  var closed = false;

  @override
  Future<AgentsAddress> connectAgents() async {
    connects++;
    if (failures.isNotEmpty) throw failures.removeAt(0);
    return AgentsAddress(uri: host.uri, token: 'agents-token');
  }

  @override
  Future<Uri> dshAddress(int port) async => host.uri;

  @override
  void dropAgents() => agentDrops++;

  @override
  void dropDsh() => dshDrops++;

  @override
  void onConnected() {}

  @override
  Future<void> close() async => closed = true;
}

class _Paired extends ComputersController {
  @override
  ComputersState build() => const ComputersState(
    loaded: true,
    computers: [PairedComputer(id: 'desk', name: 'Desk', key: 'test')],
  );
}

class _ThisHost extends ActiveHostController {
  @override
  HostRef build() => HostRef.thisComputer;
}

class _Across extends SettingsController {
  @override
  AppSettings build() => const AppSettings(loaded: true, hiveAcross: true);
}

void main() {
  const paired = HostRef.computer('desk');
  late _Host host;
  late _Road road;
  final clients = <String>[];
  final links = <ComputerLink>[];

  ComputerLink link({
    bool retryFirstOpen = true,
    bool autoStartDsh = true,
    bool Function()? shouldStartDsh,
    Stream<void>? kicks,
  }) {
    final made = ComputerLink(
      road: road,
      name: 'Desk',
      retryFirstOpen: retryFirstOpen,
      autoStartDsh: autoStartDsh,
      shouldStartDsh: shouldStartDsh,
      kicks: kicks,
      probeEvery: const Duration(milliseconds: 100),
      backoff: Backoff(
        initial: const Duration(milliseconds: 10),
        max: const Duration(milliseconds: 20),
        maxAttempts: 3,
      ),
      connectClient: ({required baseUri, required token, required hostHeader}) async {
        clients.add('$token $hostHeader');
        return DshClient(DshConnection(baseUri, hostHeader: hostHeader));
      },
    );
    links.add(made);
    return made;
  }

  setUp(() async {
    host = await _Host.start();
    road = _Road(host);
    clients.clear();
  });

  tearDown(() async {
    for (final each in links) {
      await each.close();
    }
    links.clear();
    await host.server.close(force: true);
  });

  test('default local connection and paired Hive observation are both passive', () async {
    host.dsh = {'v': 1, 'installed': true};
    SharedPreferences.setMockInitialValues({});
    debugDesktop = true;
    addTearDown(() => debugDesktop = false);
    final container = ProviderContainer(
      overrides: [
        settingsProvider.overrideWith(_Across.new),
        activeHostProvider.overrideWith(_ThisHost.new),
        defaultHostProvider.overrideWithValue(HostRef.thisComputer),
        computersProvider.overrideWith(_Paired.new),
        networkKicksProvider.overrideWithValue(const Stream.empty()),
        computerRoadProvider(HostRef.thisComputer).overrideWithValue(_Road(host)),
        computerRoadProvider(paired).overrideWithValue(road),
      ],
    );
    addTearDown(container.dispose);
    container.listen(hiveSourcesProvider, (_, _) {});
    await _until(() => road.connects == 1);
    for (final target in [HostRef.thisComputer, paired]) {
      final connection = await container.read(remoteConnectionProvider(target).future);
      expect(connection!.hasDsh, isFalse);
      expect(await connection.client.agentHost!(), isNotNull);
    }
    final link = (container.read(hostLinkProvider(paired)) as UnifiedComputerLink).primary;
    expect(link.shouldStartDsh!(), isFalse);
    await expectLater(link.useDsh(), throwsA(isA<DshClosedException>()));
    container.read(activeHostProvider.notifier).select(paired);
    expect(link.shouldStartDsh!(), isTrue);
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), isEmpty);
    // The stand-in serves the agent API only: Web login is expected to fail.
    await expectLater(link.useDsh(), throwsA(isA<HostLinkError>()));
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), hasLength(1));
    expect(link.agents, isNotNull);
  });

  ProviderContainer watchPairedDsh() {
    SharedPreferences.setMockInitialValues({});
    final container = ProviderContainer(
      overrides: [
        activeHostProvider.overrideWith(_ThisHost.new),
        computersProvider.overrideWith(_Paired.new),
        networkKicksProvider.overrideWithValue(const Stream.empty()),
        computerRoadProvider(paired).overrideWithValue(road),
      ],
    );
    addTearDown(container.dispose);
    container.read(activeHostProvider.notifier).select(paired);
    container.listen(activeHostHasNativeDshProvider, (_, _) {});
    return container;
  }

  test('paired computer with stopped Web keeps the native DSH selector over acp:dsh', () async {
    host.dsh = {'v': 1, 'installed': true};
    final container = watchPairedDsh();
    final connection = await container.read(remoteConnectionProvider(paired).future);
    expect(connection!.hasDsh, isFalse);
    final native = container.read(activeHostHasNativeDshProvider);
    expect(native, isTrue);
    final options = resolveAgentEngineOptions(
      known: const [
        KnownAgent(id: 'acp:dsh', label: 'DSH'),
        KnownAgent(id: 'claude', label: 'Claude'),
      ],
      dshLabel: 'DSH',
      hasNativeDsh: native,
    );
    expect(options.map((option) => option.backendId), [null, 'claude']);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('passive reconnect refreshes native DSH on the same agents-only client', () async {
    final container = watchPairedDsh();
    final connection = await container.read(remoteConnectionProvider(paired).future);
    final link = (container.read(hostLinkProvider(paired)) as UnifiedComputerLink).primary;
    expect(container.read(activeHostHasNativeDshProvider), isFalse);

    host.dsh = {'v': 1, 'installed': true};
    final reconnected = link.statuses.firstWhere((s) => s.isConnected);
    road.onBroken!(const GatewayException('closed'));
    link.kick();
    await reconnected;
    expect(link.currentClient, same(connection!.client));
    expect(link.dshInstalled, isTrue);
    expect(link.dshRunning, isFalse);
    expect(container.read(activeHostHasNativeDshProvider), isTrue);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('a late passive probe cannot undo a synced DSH install', () async {
    final gate = host.blockDshProbe = Completer<void>();
    final l = link(autoStartDsh: false);
    final opening = l.open();
    await _until(() => host.seen.contains('GET /dsh-go/v1/dsh'));
    l.syncDshPresence(const DshOnComputer(installed: true));
    gate.complete();
    await opening;
    expect(l.dshInstalled, isTrue);
    expect(l.dshRunning, isFalse);
    expect(l.dshStartSkipped, isTrue);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('first demand joins the opening link and concurrent starts share one POST', () async {
    host.dsh = {'v': 1, 'installed': true};
    final l = link(autoStartDsh: false);
    await Future.wait([l.open(), l.useDsh(), l.useDsh()]);
    expect(l.hasDsh, isTrue);
    expect(road.connects, 1);
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), hasLength(1));
  });

  test('running outside PATH is reused both on open and after a passive probe', () async {
    host.dsh = {...host.started, 'installed': false};
    final l = link(autoStartDsh: false);
    await l.open();
    expect(l.hasDsh, isTrue);
    host.dsh = {'v': 1, 'installed': true};
    final other = link(autoStartDsh: false);
    await other.open();
    host.dsh = {...host.started, 'installed': false};
    await other.useDsh();
    expect(other.hasDsh, isTrue);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('running without an endpoint is neither ready nor a request to start', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': true};
    final l = link();
    await l.open();
    expect(l.hasDsh, isFalse);
    expect(l.dshStartSkipped, isFalse);
    await expectLater(l.useDsh(), throwsA(isA<DshProtocolException>()));
    expect(l.agents, isNotNull);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('clearing a key never starts Web and refuses an unreachable running endpoint', () async {
    host.dsh = {'v': 1, 'installed': true};
    final l = link(autoStartDsh: false);
    await l.open();
    await l.clearRunningProviderKey();
    host.dsh = {'v': 1, 'running': true};
    await expectLater(l.clearRunningProviderKey(), throwsA(isA<DshProtocolException>()));
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
    expect(l.agents, isNotNull);
  });

  test('unsuccessful start does not repeat the POST or break the agent connection', () async {
    host.dsh = host.started = {'v': 1, 'installed': true};
    final l = link(autoStartDsh: false);
    final agents = await l.open();
    await expectLater(l.useDsh(), throwsStateError);
    expect(l.currentClient, same(agents));
    expect(host.seen.where((s) => s.startsWith('POST')), hasLength(1));
  });

  test('a computer without DSH is connected for its agents and says it has none', () async {
    final l = link();
    final client = await l.open();
    expect(l.status.isConnected, isTrue);
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isFalse);
    expect(clients, isEmpty, reason: 'no DSH to log in to');
    expect(await client.agentHost!.call(), isNotNull);
    expect(l.agents, isNotNull);
    expect(host.seen, containsAll(['GET /dsh-go/v1/agent-host', 'GET /dsh-go/v1/dsh']));
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty, reason: 'nothing is started that is not there');
  });

  test('DSH that is installed is started, and the client is of it', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    final l = link();
    await l.open();
    expect(l.hasDsh, isTrue);
    expect(clients, ['dsh-token 127.0.0.1:4000']);
    expect(host.seen, contains('POST /dsh-go/v1/dsh'));
  });

  test('a running DSH is used as it is', () async {
    host.dsh = host.started;
    final l = link();
    await l.open();
    expect(l.hasDsh, isTrue);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('DSH can be started later, and the new client is published', () async {
    final l = link();
    await l.open();
    expect(l.hasDsh, isFalse);
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    final replaced = l.clients.first;
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(await replaced, same(l.currentClient));
  });

  for (final upgrading in [false, true]) {
    test('three install clicks share one request (upgrade probe: $upgrading)', () async {
      final l = link();
      await l.open();
      final probe = upgrading ? l.useDsh() : null;
      final installs = List.generate(3, (_) => l.useDsh(install: true));
      await Future.wait([?probe, ...installs]);
      expect(host.installs, 1);
      expect(installs[1], same(installs.first));
      expect(installs[2], same(installs.first));
      expect(l.hasDsh, isTrue);
    });
  }

  test('installing first when it is not there', () async {
    final l = link();
    await l.open();
    await l.useDsh(install: true);
    expect(host.seen, contains('POST /dsh-go/v1/dsh'));
    expect(l.dshInstalled, isTrue);
    expect(l.hasDsh, isTrue);
  });

  test('statuses go through the steps to connected', () async {
    final l = link();
    final seen = <HostLinkPhase>[];
    l.statuses.listen((s) => seen.add(s.phase));
    await l.open();
    expect(seen.first, HostLinkPhase.connecting);
    expect(seen.last, HostLinkPhase.connected);
  });

  test('a way that breaks is taken again, with a new try after a wait', () async {
    final l = link();
    await l.open();
    final phases = <HostLinkPhase>[];
    l.statuses.listen((s) => phases.add(s.phase));
    road.onBroken!(const GatewayException('closed'));
    await _until(() => phases.contains(HostLinkPhase.reconnecting) && l.status.isConnected);
    expect(road.connects, 2);
    expect(road.agentDrops, greaterThan(0));
    expect(road.dshDrops, greaterThan(0));
  });

  test('agents are reachable while DSH is still starting', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    host.blockDshStart = Completer<void>();
    final l = link();
    final opening = l.open();
    await host.dshStartEntered.future.timeout(const Duration(seconds: 5));
    expect(l.agents, isNotNull);
    expect(await l.agentHost(), same(l.agents));
    expect(l.status.phase, HostLinkPhase.connecting);
    host.blockDshStart!.complete();
    await opening;
    expect(l.hasDsh, isTrue);
    expect(l.status.isConnected, isTrue);
  });

  test('DSH start transport failure falls back to agents-only and keeps dshInstalled', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    host.dropDshStartSocket = true;
    final l = link();
    await l.open();
    expect(l.status.isConnected, isTrue);
    expect(l.agents, isNotNull);
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isTrue);
    expect(l.dshStartSkipped, isFalse);
    expect(road.agentDrops, 0);
  });

  test('DSH login 401 falls back to agents-only without dropping agents', () async {
    host.dsh = host.started;
    final l = ComputerLink(
      road: road,
      name: 'Desk',
      retryFirstOpen: false,
      connectClient: ({required baseUri, required token, required hostHeader}) async {
        throw const DshHttpException(401, 'stale');
      },
    );
    links.add(l);
    await l.open();
    expect(l.status.isConnected, isTrue);
    expect(l.agents, isNotNull);
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isTrue);
    expect(road.dshDrops, 1);
    expect(road.agentDrops, 0);
  });

  test('stopped DSH stays stopped after mux loss until explicit demand', () async {
    host.dsh = host.started;
    final l = link();
    final original = await l.open();
    final agentsBefore = l.agents;
    final replaced = l.clients.first;
    host.started = {'v': 1, 'installed': true, 'running': true, 'port': 4001, 'token': 'dsh-token-2'};
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    original.mux.ready().ignore();
    final next = await replaced.timeout(const Duration(seconds: 5));
    expect(next, isNot(same(original)));
    expect(l.hasDsh, isFalse);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(l.status.isConnected, isTrue);
    expect(l.agents, same(agentsBefore));
    expect(road.connects, 1);
    expect(road.agentDrops, 0);
    expect(road.dshDrops, greaterThan(0));
    expect(clients.last, 'dsh-token-2 127.0.0.1:4001');
  });

  test('a previously running Web stays stopped across a road reconnect', () async {
    host.dsh = host.started;
    final l = link(autoStartDsh: false, shouldStartDsh: () => true);
    await l.open();
    host.dsh = {'v': 1, 'installed': true};
    final reconnected = l.statuses.firstWhere((s) => s.isConnected);
    road.onBroken!(const GatewayException('closed'));
    await reconnected;
    expect(l.hasDsh, isFalse);
    expect(l.dshStartSkipped, isTrue);
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), isEmpty);
  });

  test('unauthorized DSH mux re-logs in alone without dropping healthy agents', () async {
    host.dsh = host.started;
    host.dshMuxStatus = 401;
    final l = link();
    final original = await l.open();
    final agentsBefore = l.agents;
    final replaced = l.clients.first;
    host.dsh = host.started = {'v': 1, 'installed': true, 'running': true, 'port': 4002, 'token': 'dsh-token-fresh'};
    original.mux.ready().ignore();
    final next = await replaced.timeout(const Duration(seconds: 5));
    expect(next, isNot(same(original)));
    expect(l.hasDsh, isTrue);
    expect(l.status.isConnected, isTrue);
    expect(l.agents, same(agentsBefore));
    expect(road.connects, 1);
    expect(road.agentDrops, 0);
    expect(road.dshDrops, greaterThan(0));
    expect(clients.last, 'dsh-token-fresh 127.0.0.1:4002');
  });

  test('an unreachable computer is retried until it answers', () async {
    road.failures.addAll([const GatewayException('unreachable'), const GatewayException('unreachable')]);
    final l = link();
    await l.open();
    expect(road.connects, 3);
    expect(l.status.isConnected, isTrue);
  });

  test('one that does not know this device fails at once, and retrying does not help', () async {
    road.failures.add(const GatewayException('unknown'));
    final l = link();
    await expectLater(l.open(), throwsA(isA<HostLinkError>()));
    expect(l.status.phase, HostLinkPhase.failed);
    expect(l.status.error!.kind, HostLinkErrorKind.authFailed);
    expect(l.status.error!.retryable, isFalse);
    expect(road.connects, 1);
  });

  test('relay-auth fails immediately with an actionable auth error instead of unreachable', () async {
    road.failures.add(const GatewayException('relay-auth', 'invalid relay token'));
    final l = link();
    await expectLater(l.open(), throwsA(isA<HostLinkError>()));
    expect(l.status.phase, HostLinkPhase.failed);
    expect(l.status.error!.kind, HostLinkErrorKind.authFailed);
    expect(l.status.error!.retryable, isFalse);
    expect(l.status.error!.message, contains('中继访问令牌'));
    expect(road.connects, 1);
  });

  test('relay busy maps to a retryable unavailable error and recovers when the relay frees up', () async {
    road.failures.add(const GatewayException('busy', 'host is busy'));
    final seen = <HostLinkStatus>[];
    final l = link();
    l.statuses.listen(seen.add);
    await l.open();
    expect(l.status.isConnected, isTrue);
    expect(road.connects, 2);
    final busyStatus = seen.firstWhere((s) => s.phase == HostLinkPhase.reconnecting);
    expect(busyStatus.error!.kind, HostLinkErrorKind.unavailable);
    expect(busyStatus.error!.retryable, isTrue);
    expect(busyStatus.error!.message, contains('中继'));
  });

  test('gives up after the retries and says how often', () async {
    road.failures.addAll(List.filled(10, const GatewayException('unreachable')));
    final l = link();
    await expectLater(l.open(), throwsA(isA<HostLinkError>()));
    expect(l.status.phase, HostLinkPhase.failed);
    expect(l.status.error!.retryable, isTrue);
    expect(road.connects, 4);
  });

  test('"test the connection" reports the first failure', () async {
    road.failures.add(const GatewayException('unreachable'));
    final l = link(retryFirstOpen: false);
    await expectLater(l.open(), throwsA(isA<HostLinkError>()));
    expect(road.connects, 1);
  });

  test('a host that stops answering is noticed and reconnected', () async {
    final l = link();
    await l.open();
    host.hostAnswers = 500;
    await _until(() => l.status.phase == HostLinkPhase.reconnecting);
    host.hostAnswers = 200;
    await _until(() => l.status.isConnected);
  });

  test('a kick while reconnecting skips the wait', () async {
    final kicks = StreamController<void>.broadcast();
    addTearDown(kicks.close);
    road.failures.add(const GatewayException('unreachable'));
    final l = ComputerLink(
      road: road,
      name: 'Desk',
      kicks: kicks.stream,
      backoff: Backoff(initial: const Duration(seconds: 30), max: const Duration(seconds: 30)),
    );
    links.add(l);
    final opened = l.open();
    await _until(() => l.status.phase == HostLinkPhase.reconnecting);
    kicks.add(null);
    await opened.timeout(const Duration(seconds: 5));
    expect(l.status.isConnected, isTrue);
  });

  test('closing closes the way', () async {
    final l = link();
    await l.open();
    await l.close();
    expect(road.closed, isTrue);
    expect(l.status.phase, HostLinkPhase.idle);
  });

  test('autoStartDsh=false skips starting stopped DSH and lets useDsh start it on demand', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    final l = link(retryFirstOpen: false, autoStartDsh: false);
    await l.open();
    expect(l.status.isConnected, isTrue);
    expect(l.agents, isNotNull);
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isTrue);
    expect(l.dshStartSkipped, isTrue);
    expect(host.seen, contains('GET /dsh-go/v1/dsh'));
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);

    final replaced = l.clients.first;
    await l.useDsh();
    expect(await replaced, same(l.currentClient));
    expect(l.hasDsh, isTrue);
    expect(host.seen, contains('POST /dsh-go/v1/dsh'));
  });

  test('autoStartDsh=false still reuses an already-running DSH', () async {
    host.dsh = host.started;
    final l = link(retryFirstOpen: false, autoStartDsh: false);
    await l.open();
    expect(l.status.isConnected, isTrue);
    expect(l.hasDsh, isTrue);
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
  });

  test('selecting a paired host during its passive open is not itself Web demand', () async {
    host.dsh = {'v': 1, 'installed': true};
    var selected = false;
    final l = link(autoStartDsh: false, shouldStartDsh: () => selected);
    final opening = l.open();
    selected = true;
    await opening;
    expect(l.hasDsh, isFalse);
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), isEmpty);
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(host.seen.where((s) => s == 'POST /dsh-go/v1/dsh'), hasLength(1));
  });

  test('useDsh re-probes and starts DSH even when initial dshInstalled was false', () async {
    host.dsh = {'v': 1, 'installed': false, 'running': false};
    final l = link(retryFirstOpen: false, autoStartDsh: false);
    await l.open();
    expect(l.dshInstalled, isFalse);
    expect(l.hasDsh, isFalse);

    host.dsh = {'v': 1, 'installed': true, 'running': false};
    await l.useDsh();
    expect(l.dshInstalled, isTrue);
    expect(l.hasDsh, isTrue);
  });

  test('failed useDsh clears in-flight lock so a subsequent retry succeeds', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    host.dropDshStartSocket = true;
    final l = link(retryFirstOpen: false, autoStartDsh: false);
    await l.open();
    expect(l.hasDsh, isFalse);

    await expectLater(l.useDsh(), throwsA(isA<DshException>()));
    expect(l.hasDsh, isFalse);

    host.dropDshStartSocket = false;
    await l.useDsh();
    expect(l.hasDsh, isTrue);
  });
}

Future<void> _until(bool Function() done) async {
  for (var i = 0; i < 200 && !done(); i++) {
    await Future<void>.delayed(const Duration(milliseconds: 50));
  }
  expect(done(), isTrue);
}

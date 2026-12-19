// The link to a computer, over a stand-in for its host (an HTTP server) and for the way to it.

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:dsh_app/remote/computer/computer_link.dart';
import 'package:dsh_app/remote/computer/computer_road.dart';
import 'package:dsh_app/remote/link_status.dart';
import 'package:dsh_app/state/account_state.dart';
import 'package:dsh_app/state/connection_state.dart';
import 'package:dsh_app/state/workspaces_state.dart';
import 'package:dsh_app/state/hosts_state.dart';
import 'package:dsh_client/dsh_client.dart';
import 'package:dsh_remote/dsh_remote.dart' show GatewayException;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';

import '../workspace/support.dart' show FakeWorkspaceHost;

/// The routes of a computer's host that the link uses.
class _Host {
  _Host._(this.server);

  final HttpServer server;
  Map<String, Object?> dsh = {'v': 1, 'installed': false};
  Map<String, Object?> started = {'v': 1, 'installed': true, 'running': true, 'port': 4000, 'token': 'dsh-token'};
  int hostAnswers = 200;
  bool sessionRunning = false;
  Completer<void>? blockSessions;
  int unsetStatus = 200;
  int dshMuxStatus = 404;
  Completer<void>? blockDshStart;
  bool dropDshStartSocket = false;
  final seen = <String>[];
  final dshStartEntered = Completer<void>();

  static Future<_Host> start() async {
    final host = _Host._(await HttpServer.bind(InternetAddress.loopbackIPv4, 0));
    host.server.listen((request) async {
      final path = request.uri.path;
      host.seen.add('${request.method} $path');
      final data = await utf8.decoder.bind(request).join();
      Object? body;
      var status = 200;
      if (path == '/dsh-go/v1/agent-host') {
        status = host.hostAnswers;
        body = {'v': 1, 'version': '2.1.0', 'build': 'abc'};
      } else if (path == '/dsh-go/v1/dsh') {
        if (request.method == 'POST') {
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
      } else if (path == '/api/credentials/unset') {
        status = host.unsetStatus;
        body = {
          'type': 'server-response',
          'rpcId': jsonDecode(data)['rpcId'],
          'result': {'ok': true, 'value': {}},
        };
      } else if (path == '/api/session/list') {
        await host.blockSessions?.future;
        body = {
          'type': 'server-response',
          'rpcId': jsonDecode(data)['rpcId'],
          'result': {
            'ok': true,
            'value': {
              'items': [
                {'sessionId': 'chat', 'running': host.sessionRunning, 'agentAvailable': false},
              ],
            },
          },
        };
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

class _Road implements ComputerRoad {
  _Road(this.host);

  final _Host host;
  final failures = <Object>[];
  var connects = 0;
  var agentDrops = 0;
  var dshDrops = 0;
  var closed = false;

  @override
  void Function(GatewayException reason)? onBroken;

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
  Future<void> close() async => closed = true;
}

void main() {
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

  test('stopped DSH stays asleep on mux recovery and wakes on demand without dropping healthy agents', () async {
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
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(l.status.isConnected, isTrue);
    expect(l.agents, same(agentsBefore));
    expect(road.connects, 1);
    expect(road.agentDrops, 0);
    expect(road.dshDrops, greaterThan(0));
    expect(clients.last, 'dsh-token-2 127.0.0.1:4001');
  });

  test('an unusable live Web ends mux recovery without starting another Web', () async {
    host.dsh = host.started;
    final l = link(autoStartDsh: false);
    final original = await l.open();
    final replacement = l.clients.first;
    host.dsh = {'installed': false, 'running': true, 'probeFailed': true};
    original.mux.ready().ignore();
    await replacement.timeout(const Duration(seconds: 5));
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isTrue);
    expect(road.agentDrops, 0);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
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

  test('desktop host provider does not turn the default DSH choice into a start request', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    final container = ProviderContainer(
      overrides: [
        computerRoadProvider(HostRef.thisComputer).overrideWithValue(road),
        networkKicksProvider.overrideWithValue(const Stream.empty()),
      ],
    );
    addTearDown(container.dispose);
    final subscription = container.listen(hostLinkProvider(HostRef.thisComputer), (_, _) {});
    final l = subscription.read()! as ComputerLink;
    await l.open();
    await container.pump();
    expect(l.hasDsh, isFalse);
    expect(l.dshStartSkipped, isTrue);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
  });

  test('terminal loopback failure clears demand and never enters backoff', () async {
    final l = ComputerLink(road: LoopbackRoad(() async => throw StateError('host stopped')));
    links.add(l);
    final c = ProviderContainer(overrides: [hostLinkProvider(HostRef.thisComputer).overrideWithValue(l)]);
    addTearDown(c.dispose);
    for (var i = 0; i < 2; i++) {
      final use = c.read(desktopDshProvider.notifier).use();
      expect(c.read(desktopDshProvider), isTrue);
      await expectLater(use.timeout(const Duration(seconds: 1)), throwsA(isA<HostLinkError>()));
      expect(l.status.phase, HostLinkPhase.failed);
      expect(c.read(desktopDshProvider), isFalse);
    }
  });

  test('external endpoint works without a CLI on open and after release', () async {
    host.dsh = {...host.started, 'installed': false};
    final l = link(autoStartDsh: false);
    await l.open();
    expect(l.hasDsh, isTrue);
    await l.releaseDsh();
    expect(l.hasDsh, isFalse);
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
  });

  test('terminal loopback failure interrupts sign-in even before the API waiter', () async {
    final l = ComputerLink(road: LoopbackRoad(() async => throw StateError('host stopped')));
    links.add(l);
    final c = ProviderContainer(
      overrides: [
        defaultHostProvider.overrideWithValue(HostRef.thisComputer),
        hostLinkProvider(HostRef.thisComputer).overrideWithValue(l),
      ],
    );
    addTearDown(c.dispose);
    final result = c.read(accountProvider.notifier).signIn();
    expect(await result.timeout(const Duration(seconds: 1)), SignInResult.failed);
    expect(c.read(accountProvider).signingIn, isFalse);
    expect(c.read(desktopDshProvider), isFalse);
  });

  test('Hive observing a paired computer stays passive until it becomes active', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    const paired = HostRef.computer('paired');
    final c = ProviderContainer(
      overrides: [
        computerRoadProvider(paired).overrideWithValue(road),
        hostNameProvider(paired).overrideWithValue('desk'),
        networkKicksProvider.overrideWithValue(const Stream.empty()),
      ],
    );
    addTearDown(c.dispose);
    final provider = remoteConnectionProvider(paired);
    c.listen(provider, (_, _) {});
    expect((await c.read(provider.future))!.hasDsh, isFalse);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
    expect((c.read(hostLinkProvider(paired))! as ComputerLink).autoStartDsh, isFalse);
  });

  test('selecting a paired computer already observed by Hive promotes its connection', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    const paired = HostRef.computer('paired');
    final l = link(autoStartDsh: false);
    final c = ProviderContainer(
      overrides: [hostLinkProvider(paired).overrideWithValue(l), hostNameProvider(paired).overrideWithValue('desk')],
    );
    addTearDown(c.dispose);
    final provider = remoteConnectionProvider(paired);
    c.listen(provider, (_, _) {});
    expect((await c.read(provider.future))!.hasDsh, isFalse);
    c.read(activeHostProvider.notifier).select(paired);
    await _until(() => c.read(provider).value?.hasDsh == true);
    expect(host.seen.where((v) => v == 'POST /dsh-go/v1/dsh'), hasLength(1));
  });

  test('login starting during the idle probe prevents release until it finishes', () async {
    host.dsh = host.started;
    host.blockSessions = Completer<void>();
    final l = link(autoStartDsh: false);
    final client = await l.open();
    var signingIn = false;
    final release = l.releaseDsh(canRelease: () => !signingIn);
    await _until(() => host.seen.contains('POST /api/session/list'));
    signingIn = true;
    host.blockSessions!.complete();
    await release;
    expect(l.currentClient, same(client));
    signingIn = false;
    await _until(() => !l.hasDsh);
  });

  test('a hidden running session releases on the next idle probe without another click', () async {
    host.dsh = host.started;
    host.sessionRunning = true;
    final l = link(autoStartDsh: false);
    await l.open();
    await l.releaseDsh();
    expect(l.hasDsh, isTrue);
    host.sessionRunning = false;
    await _until(() => !l.hasDsh);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
  });

  test('an explicit clear against stopped Web never goes through startup, even on a cold link', () async {
    host.dsh = {'installed': true, 'running': false};
    final l = link();
    await l.clearRunningProviderKey();
    expect(host.seen, ['GET /dsh-go/v1/dsh']);
    expect(l.currentClient, isNull);
  });

  test('a failed probe of live Web rejects clear and cannot turn into a second start', () async {
    host.dsh = {'installed': true, 'running': true, 'port': null, 'token': null, 'probeFailed': true};
    final l = link();
    await expectLater(l.clearRunningProviderKey(), throwsA(isA<DshProtocolException>()));
    expect(host.seen, ['GET /dsh-go/v1/dsh']);
    await l.open();
    expect(l.hasDsh, isFalse);
    expect(l.dshInstalled, isTrue);
    await expectLater(l.useDsh(), throwsA(isA<DshProtocolException>()));
    expect(host.seen.where((s) => s.startsWith('POST')), isEmpty);
    expect(clients, isEmpty);
  });

  test('explicit key removal after release uses running Web only and surfaces rejection', () async {
    host.dsh = host.started;
    final l = link(autoStartDsh: false);
    final c = ProviderContainer(overrides: [hostLinkProvider(HostRef.thisComputer).overrideWithValue(l)]);
    addTearDown(c.dispose);
    final provider = remoteConnectionProvider(HostRef.thisComputer);
    c.listen(provider, (_, _) {});
    await c.read(provider.future);
    await l.releaseDsh();
    final agentsOnly = l.currentClient;
    final desktop = c.read(desktopDshProvider.notifier);
    const unset = 'POST /api/credentials/unset';
    expect(host.seen, isNot(contains(unset)));
    await desktop.clearApiKey();
    expect(host.seen.where((v) => v == unset), hasLength(1));
    expect(l.currentClient, same(agentsOnly));
    host.unsetStatus = 403;
    await expectLater(desktop.clearApiKey(), throwsA(isA<DshException>()));
    host.dsh = {'installed': true, 'running': false};
    await desktop.clearApiKey();
    expect(host.seen.where((v) => v == unset), hasLength(2));
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
    expect(l.hasDsh, isFalse);
  });

  for (final switchHost in [false, true]) {
    test('agents-only workspace registration wakes DSH and respects host switch: $switchHost', () async {
      host.dsh = {'v': 1, 'installed': true, 'running': false};
      host.blockDshStart = Completer<void>();
      const folder = r'E:\test';
      final registry = FakeWorkspaceHost(folders: [folder]);
      final l = ComputerLink(
        road: road,
        autoStartDsh: false,
        connectClient: ({required baseUri, required token, required hostHeader}) async =>
            DshClient.withCarrier(registry),
      );
      links.add(l);
      final c = ProviderContainer(
        overrides: [
          defaultHostProvider.overrideWithValue(HostRef.thisComputer),
          hostLinkProvider(HostRef.thisComputer).overrideWithValue(l),
        ],
      );
      addTearDown(c.dispose);
      c.listen(remoteConnectionProvider(HostRef.thisComputer), (_, _) {});
      await c.read(remoteConnectionProvider(HostRef.thisComputer).future);
      expect(c.read(activeConnectionProvider).value!.hasDsh, isFalse);
      final adding = c.read(workspacesProvider.notifier).add(folder);
      await host.dshStartEntered.future.timeout(const Duration(seconds: 2));
      if (switchHost) c.read(activeHostProvider.notifier).select(const HostRef.computer('other'));
      host.blockDshStart!.complete();
      if (switchHost) {
        await expectLater(adding, throwsA(isA<DshTransportException>()));
        expect(registry.argsOf('workspace/create'), isEmpty);
      } else {
        expect((await adding).path, folder);
        expect(registry.argsOf('workspace/create'), hasLength(1));
        expect(c.read(workspacesProvider).workspaces.single.path, folder);
      }
    });
  }

  test('desktop loopback opens Agents-only by default, including when DSH is installed', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    final l = ComputerLink(
      road: LoopbackRoad(() async => AgentHostPlace(port: host.server.port, token: 'fixture')),
    );
    links.add(l);
    await l.open();
    expect(l.dshInstalled, isTrue);
    expect(l.hasDsh, isFalse);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
  });

  test('demand during open waits for the host and coalesces simultaneous starts', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    host.blockDshStart = Completer<void>();
    final l = link(autoStartDsh: false);
    final opening = l.open();
    final use = l.useDsh();
    await host.dshStartEntered.future.timeout(const Duration(seconds: 5));
    final next = l.useDsh();
    expect(next, same(use));
    host.blockDshStart!.complete();
    await opening;
    await use;
    expect(l.hasDsh, isTrue);
    expect(host.seen.where((v) => v == 'POST /dsh-go/v1/dsh'), hasLength(1));
    expect(clients, hasLength(1));
  });

  test('desktop demand exposes loading and publishes the full client before resuming callers', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    host.blockDshStart = Completer<void>();
    final l = link(autoStartDsh: false);
    final container = ProviderContainer(overrides: [hostLinkProvider(HostRef.thisComputer).overrideWithValue(l)]);
    addTearDown(container.dispose);
    final conn = remoteConnectionProvider(HostRef.thisComputer);
    final subscription = container.listen(conn, (_, _) {});
    expect((await container.read(conn.future))?.hasDsh, isFalse);
    final waking = container.read(desktopDshProvider.notifier).use();
    await host.dshStartEntered.future.timeout(const Duration(seconds: 5));
    expect(container.read(desktopDshProvider), isTrue);
    host.blockDshStart!.complete();
    expect(await waking, isTrue);
    expect(container.read(desktopDshProvider), isFalse);
    expect(subscription.read().value?.hasDsh, isTrue);
    expect(subscription.read().value?.client, same(l.currentClient));
  });

  test('release keeps running chats and publishes Agents-only only after idle', () async {
    host.dsh = host.started;
    final l = link(autoStartDsh: false);
    final original = await l.open();
    final agents = l.agents;
    host.sessionRunning = true;
    await l.releaseDsh();
    expect(l.currentClient, same(original));
    host.sessionRunning = false;
    final releasing = l.releaseDsh();
    await l.useDsh();
    await releasing;
    expect(l.currentClient, same(original));
    final replacement = l.clients.first;
    await l.releaseDsh();
    expect(await replacement, isNot(same(original)));
    expect(l.hasDsh, isFalse);
    expect(l.agents, same(agents));
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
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

  test('host reconnect after release stays Agents-only until explicit demand', () async {
    host.dsh = host.started;
    final l = link(autoStartDsh: false);
    await l.open();
    expect(l.hasDsh, isTrue);
    await l.releaseDsh();
    final agentsOnly = l.currentClient;
    expect(l.hasDsh, isFalse);
    road.onBroken!(const GatewayException('closed'));
    expect(await l.open(), same(agentsOnly));
    expect(road.connects, 2);
    expect(l.hasDsh, isFalse);
    expect(clients, hasLength(1));
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(clients, hasLength(2));
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
  });

  test('hiding while already Agents-only also leaves a newly discovered Web alone', () async {
    host.dsh = {'installed': true, 'running': false};
    final l = link(autoStartDsh: false);
    await l.open();
    await l.releaseDsh();
    host.dsh = host.started;
    road.onBroken!(const GatewayException('closed'));
    await l.open();
    expect(l.hasDsh, isFalse);
    expect(clients, isEmpty);
    await l.useDsh();
    expect(l.hasDsh, isTrue);
  });

  test('reconnect never spawns stopped Web even if startup preference changed', () async {
    host.dsh = {'v': 1, 'installed': true, 'running': false};
    var wantDsh = false;
    final l = link(retryFirstOpen: false, autoStartDsh: false, shouldStartDsh: () => wantDsh);
    await l.open();
    expect(l.hasDsh, isFalse);

    wantDsh = true;
    final phases = <HostLinkPhase>[];
    l.statuses.listen((s) => phases.add(s.phase));
    road.onBroken!(const GatewayException('closed'));
    await _until(() => phases.contains(HostLinkPhase.reconnecting) && l.status.isConnected);
    expect(l.hasDsh, isFalse);
    expect(host.seen, isNot(contains('POST /dsh-go/v1/dsh')));
    await l.useDsh();
    expect(l.hasDsh, isTrue);
    expect(host.seen, contains('POST /dsh-go/v1/dsh'));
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

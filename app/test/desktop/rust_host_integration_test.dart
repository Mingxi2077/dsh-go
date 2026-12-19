import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:dsh_app/desktop/local_computer.dart';
import 'package:dsh_app/desktop/platform.dart';
import 'package:dsh_app/desktop/this_computer.dart';
import 'package:dsh_app/desktop/window.dart';
import 'package:dsh_app/desktop/windows_firewall.dart';
import 'package:dsh_app/state/draft_store.dart';
import 'package:dsh_client/dsh_client.dart' show DshHttpException;
import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart' show Locale;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final messenger = TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
  const native = MethodChannel('dsh/windows');
  const manager = MethodChannel('window_manager');
  final window = DesktopWindow.instance;
  late Directory home;
  late HttpServer server;
  late File executable;
  late Map<String, Object> endpoint;
  late List<String> calls;
  late List<Object?> registrations;
  String? pendingAction;
  String? focusAction;
  String? renderMode;
  late bool legacy;
  late bool ownsTray;
  late bool autoStart;
  String? runningProgram;
  String? hostResponse;
  late int registerStatus;
  late Future<void> Function() disconnect;
  Future<void> Function()? beforeProbe;
  Future<void> Function()? beforeRegisterReply;
  late Completer<void> closed;
  late Completer<void> pairStarted;
  late Completer<void> releasePair;

  setUp(() async {
    final savedHttp = HttpOverrides.current;
    HttpOverrides.global = null;
    addTearDown(() => HttpOverrides.global = savedHttp);
    debugDesktop = true;
    home = Directory.systemTemp.createTempSync('desktop host ');
    server = await HttpServer.bind(InternetAddress.loopbackIPv4, 0);
    endpoint = {'port': server.port, 'token': 'fixture', 'engine': 'rust', 'tray': true};
    calls = [];
    registrations = [];
    pendingAction = focusAction = renderMode = null;
    legacy = false;
    ownsTray = true;
    autoStart = false;
    runningProgram = null;
    hostResponse = null;
    registerStatus = 200;
    beforeProbe = null;
    beforeRegisterReply = null;
    pairStarted = Completer<void>();
    releasePair = Completer<void>();
    server.listen((request) async {
      final response = request.response;
      calls.add('${request.method} ${request.uri}');
      if (request.cookies.single.value != endpoint['token']) {
        response.statusCode = 401;
      } else if (request.uri.path == '/dsh-go/v1/host') {
        if (request.method == 'GET') await beforeProbe?.call();
        if (request.method == 'POST') {
          final body = jsonDecode(await utf8.decoder.bind(request).join()) as Map;
          registrations.add(body);
          if (body['action'] == 'autostart' && registerStatus == 200) autoStart = body['on'] as bool;
          if (body['action'] == 'take-tray-action') {
            final action = focusAction;
            await beforeRegisterReply?.call();
            response.write(jsonEncode({'action': action}));
            await response.close();
            return;
          }
          response.statusCode = registerStatus;
          await beforeRegisterReply?.call();
        }
        if (legacy && (request.method == 'GET' || registerStatus == 200)) response.statusCode = 404;
        if (response.statusCode == 200) {
          response.write(
            hostResponse ??
                jsonEncode({
                  'v': 1,
                  'version': '2.1.2',
                  'engine': 'rust',
                  'trayOwned': ownsTray,
                  'autostart': {'supported': true, 'on': autoStart},
                  if (request.method == 'POST') 'pendingTrayAction': pendingAction,
                  'executable': runningProgram ?? executable.resolveSymbolicLinksSync(),
                }),
          );
        }
      } else if (legacy && request.uri.path == '/dsh-go/v1/agent-host') {
        response.write('{"v":1,"version":"2.1.2"}');
      } else if (request.uri.path == '/dsh-go/v1/gateway' && request.method == 'POST') {
        expect(jsonDecode(await utf8.decoder.bind(request).join()), {'action': 'pair'});
        pairStarted.complete();
        await releasePair.future;
        response.write(jsonEncode({'id': 'old-host'}));
      } else if (request.uri.path == '/dsh-go/v1/gateway') {
        response.bufferOutput = false;
        response.headers.contentType = ContentType('text', 'event-stream', charset: 'utf-8');
        response.write('data: {}\n\n');
        final flushed = response.flush();
        disconnect = () async {
          await flushed;
          await response.close();
        };
        return;
      } else {
        response.statusCode = 404;
      }
      await response.close();
    });
    executable = File('${home.path}/dsh-agent-host${Platform.isWindows ? '.cmd' : ''}');
    executable.writeAsStringSync(
      Platform.isWindows
          ? '@echo off\r\necho %*>>args.txt\r\necho ${jsonEncode(endpoint)}\r\n'
          : '#!/bin/sh\necho "\$@" >>args.txt\necho \'${jsonEncode(endpoint)}\'\n',
    );
    if (!Platform.isWindows) Process.runSync('chmod', ['+x', executable.path]);
    SharedPreferences.setMockInitialValues({});
    closed = Completer<void>();
    window.debugReset();
    window.debugUseNativeWindowsTray = true;
    window.debugQuitGrace = Duration.zero;
    window.debugExit = (code) {
      calls.add('exit $code');
      closed.complete();
    };
    messenger.setMockMethodCallHandler(native, (call) async {
      calls.add(call.method);
      if (call.method == 'getRenderMode') return {'effective': renderMode ?? 'auto'};
      if (call.method == 'setRenderMode') {
        expect(call.arguments, {'mode': 'auto', 'restart': true});
      }
      if (call.method == 'allowFirewall') {
        calls.add('${(call.arguments as Map)['program']}');
        return {'status': 'cancelled'};
      }
      return true;
    });
    messenger.setMockMethodCallHandler(manager, (call) async {
      calls.add(call.method);
      if (call.method == 'hide' && window.isTrayReady) closed.complete();
      if (call.method == 'getBounds') return {'x': 12.0, 'y': 14.0, 'width': 960.0, 'height': 650.0};
      return false;
    });
  });

  tearDown(() async {
    window.debugReset();
    debugDesktop = false;
    messenger.setMockMethodCallHandler(manager, null);
    messenger.setMockMethodCallHandler(native, null);
    await server.close(force: true);
    home.deleteSync(recursive: true);
  });

  LocalHost createHost({bool tray = true, bool bundled = false}) => LocalHost(
    place: LocalHostPlace(
      home: home,
      dataRoot: Directory('${home.path}/custom data'),
      bundledNode: '${home.path}/missing-node.exe',
      exeDir: home,
      environment: {if (!bundled) 'DSH_GO_RUST_HOST': executable.path, 'PATH': ''},
    ),
    loadPackage: () => fail('Rust must not load the JS host'),
    uiExecutable: tray ? '${home.path}/desktop ui.exe' : null,
    enableHostTray: tray,
    probeAttempts: 1,
  );

  void running(LocalHost host) {
    host.place.data.createSync(recursive: true);
    File('${host.place.data.path}/host.json').writeAsStringSync(jsonEncode(endpoint));
  }

  test('external binary overrides bundled executable only while present', () {
    final name = Platform.isWindows ? 'dsh-agent-host.exe' : 'dsh-agent-host';
    final bundled = File('${home.path}/data/host/$name')..createSync(recursive: true);
    final place = LocalHostPlace(home: home, exeDir: home, environment: {'DSH_GO_RUST_HOST': executable.path});
    expect(place.bundledRustHost, executable.path);
    executable.deleteSync();
    expect(place.bundledRustHost, bundled.path);
    bundled.deleteSync();
    expect(place.bundledRustHost, isNull);
  });

  test('cold start without Node or assets probes Rust, warm start registers UI without respawning', () async {
    final host = createHost();
    final found = await host.ensure();
    expect(found.port, server.port);
    expect(host.program, executable.path);
    expect(host.hostOwnsTray, isTrue);
    expect(calls, contains('GET /dsh-go/v1/host'));
    expect(Directory('${host.place.root.path}/host').existsSync(), isFalse);
    running(host);
    ownsTray = false;
    await host.ensure();
    expect(registrations, hasLength(2));
    for (final body in registrations) {
      expect(body, {'action': 'register-ui', 'exe': host.uiExecutable, 'trayMenu': isA<Map>()});
    }
    expect(host.hostOwnsTray, isFalse);
    final args = File('${host.place.root.path}/args.txt').readAsLinesSync().single.replaceAll('"', '');
    expect(args, 'start --json --data ${host.place.data.path} --tray --launch-ui ${host.uiExecutable}');
  });

  test('program-only status identifies the bundle but conflicting executable paths cannot authorize it', () async {
    final host = createHost();
    running(host);
    final status = <String, Object>{
      'engine': 'rust',
      'trayOwned': true,
      'v': 1,
      'version': '2.1.2',
      'program': executable.resolveSymbolicLinksSync(),
    };
    hostResponse = jsonEncode(status);
    await host.ensure();
    expect(host.program, executable.path);
    status['executable'] = '${home.path}/other/dsh-agent-host.exe';
    hostResponse = jsonEncode(status);
    await host.ensure();
    expect(host.program, isNull);
  });

  test('a stop during a stale endpoint probe prevents automatic restart', () async {
    final host = createHost();
    running(host);
    beforeProbe = () async {
      File('${host.place.data.path}/stopped.json').writeAsStringSync('{}');
      hostResponse = '{}';
    };
    await expectLater(host.ensure(reconnect: true), throwsA(isA<LocalHostException>()));
    expect(File('${host.place.root.path}/args.txt').existsSync(), isFalse);
  });

  test('no tray or UI argument when headless, status wins over startup flag', () async {
    ownsTray = false;
    final host = createHost(tray: false);
    await host.ensure();
    expect(host.hostOwnsTray, isFalse);
    final args = File('${host.place.root.path}/args.txt').readAsStringSync().trim().replaceAll('"', '');
    expect(args, 'start --json --data ${host.place.data.path} --no-tray');
  });

  test('Rust discovery rejects unrelated HTTP 200 responses before register-ui', () async {
    final host = createHost();
    running(host);
    for (hostResponse in [
      '{}',
      '<html>Welcome</html>',
      '[]',
      '{"engine":"node","trayOwned":true,"v":1,"version":"2.1.2"}',
      '{"engine":"rust","trayOwned":true,"v":1.0,"version":"2.1.2"}',
      '{"engine":"rust","trayOwned":1,"v":1,"version":"2.1.2"}',
      '{"engine":"rust","trayOwned":true,"v":2,"version":"2.1.2"}',
      '{"engine":"rust","trayOwned":true,"v":1,"version":"  "}',
    ]) {
      await expectLater(host.ensure(), throwsA(isA<LocalHostException>()), reason: hostResponse);
      expect(registrations, isEmpty);
      expect(host.hostOwnsTray, isFalse);
      expect(host.program, isNull);
    }
  });

  for (final missing in ['v', 'version', 'both']) {
    test('Rust discovery rejects missing $missing', () async {
      final host = createHost();
      running(host);
      hostResponse = jsonEncode({
        'engine': 'rust',
        'trayOwned': true,
        if (missing == 'version') 'v': 1,
        if (missing == 'v') 'version': '2.1.2',
      });
      await expectLater(host.ensure(), throwsA(isA<LocalHostException>()));
      expect(registrations, isEmpty);
      expect(host.hostOwnsTray, isFalse);
      expect(host.program, isNull);
    });
  }

  test('a legacy running Node host can decline registration and retains the Flutter tray', () async {
    legacy = true;
    endpoint = {'url': 'http://127.0.0.1:${server.port}', 'token': 'fixture'};
    final host = createHost();
    running(host);
    await host.ensure();
    expect(host.program, isNull, reason: 'The running Node executable is unknown');
    expect(host.hostOwnsTray, isFalse);
    expect(registrations, hasLength(1));
  });

  test('legacy Node registration ignores only unsupported methods, not bad requests', () async {
    legacy = true;
    final host = createHost();
    running(host);
    for (final code in [405, 501]) {
      registerStatus = code;
      await host.ensure();
      expect(host.hostOwnsTray, isFalse);
    }
    registerStatus = 400;
    await expectLater(host.ensure(), throwsA(isA<DshHttpException>().having((e) => e.statusCode, 'status', 400)));
  });

  for (final code in [400, 404, 405, 500, 501]) {
    test('Rust register-ui $code propagates without keeping tray ownership or respawning', () async {
      registerStatus = code;
      final host = createHost();
      running(host);
      await expectLater(host.ensure(), throwsA(isA<DshHttpException>().having((e) => e.statusCode, 'status', code)));
      expect(host.hostOwnsTray, isFalse);
      expect(registrations, hasLength(1));
      expect(File('${host.place.root.path}/args.txt').existsSync(), isFalse);
    });
  }

  Future<void> waitFor(ProviderContainer container, bool Function(ThisComputer) matches) async {
    final done = Completer<void>();
    final sub = container.listen(localComputerProvider, (_, next) {
      if (matches(next) && !done.isCompleted) done.complete();
    }, fireImmediately: true);
    await done.future
        .timeout(
          const Duration(seconds: 3),
          onTimeout: () {
            final state = container.read(localComputerProvider);
            fail(
              'phase=${state.phase}, epoch=${state.hostEpoch}, registrations=${registrations.length}, last=${calls.last}',
            );
          },
        )
        .whenComplete(sub.close);
  }

  Future<ProviderContainer> connected(LocalHost host) async {
    running(host);
    final container = ProviderContainer(
      overrides: [
        localHostProvider.overrideWithValue(host),
        localComputerProvider.overrideWith(() => LocalComputerController(window: window)),
        localComputerRetryProvider.overrideWithValue(const Duration(milliseconds: 50)),
        windowsFirewallProvider.overrideWithValue(const WindowsFirewallChannel(isWindows: true)),
      ],
    );
    addTearDown(container.dispose);
    await waitFor(container, (state) => state.phase == ThisComputerPhase.ready);
    return container;
  }

  for (final action in ['pair', 'check-update', 'toggle-render']) {
    test('register-ui sends localized trayMenu and dispatches pending $action', () async {
      await window.refreshTrayMenu(locale: const Locale('en'));
      pendingAction = action;
      renderMode = 'software';
      final host = createHost();
      await connected(host);
      expect(registrations.first, {
        'action': 'register-ui',
        'exe': host.uiExecutable,
        'trayMenu': {
          'open': 'Open',
          'pair': 'Pair a phone',
          'checkUpdate': 'Check for updates',
          'renderMode': 'Restore hardware rendering & restart',
          'autostart': 'Start on sign-in',
          'quit': 'Quit',
        },
      });
      expect(window.consumePairRequest(), action == 'pair');
      expect(window.consumeUpdateCheckRequest(), action == 'check-update');
      if (action == 'toggle-render') {
        await closed.future.timeout(const Duration(seconds: 3));
        expect(calls.where((method) => method == 'setRenderMode'), hasLength(1));
        expect(registrations.last, {
          'action': 'tray-menu',
          'trayMenu': containsPair('renderMode', 'Restart with software rendering'),
        });
      }
    });
  }

  test('host tray-menu follows locale changes and tolerates legacy 400/404', () async {
    await connected(createHost());
    for (registerStatus in [200, 400, 404]) {
      await window.refreshTrayMenu(locale: const Locale('zh'));
      expect(registrations.last, {'action': 'tray-menu', 'trayMenu': containsPair('pair', '配对手机')});
    }
    expect(registrations, hasLength(4));
  });

  test('focus takes one tray action and ignores a late reply across reconnect', () async {
    final container = await connected(createHost());
    focusAction = 'pair';
    final started = Completer<void>(), release = Completer<void>();
    beforeRegisterReply = () {
      started.complete();
      return release.future;
    };
    final stale = window.onWindowFocus();
    await started.future.timeout(const Duration(seconds: 3));
    await window.onWindowFocus();
    expect(registrations, hasLength(2));
    beforeRegisterReply = null;
    await disconnect();
    await waitFor(container, (state) => state.hostEpoch == 2);
    focusAction = 'check-update';
    await window.onWindowFocus();
    expect(registrations.last, {'action': 'take-tray-action'});
    expect(window.consumeUpdateCheckRequest(), isTrue);
    release.complete();
    await stale;
    expect(window.consumePairRequest(), isFalse);
    focusAction = 'pair';
    await window.onWindowFocus();
    expect(window.consumePairRequest(), isTrue);
  });

  for (final engine in ['Rust', 'Node']) {
    test('SSE disconnect followed by $engine register-ui 400 fails once until retry', () async {
      final host = createHost();
      final container = await connected(host);
      final controller = container.read(localComputerProvider.notifier);
      expect(host.hostOwnsTray, isTrue);
      legacy = engine == 'Node';
      registerStatus = 400;
      await disconnect();
      await waitFor(container, (state) => state.phase == ThisComputerPhase.failed);
      expect(
        container.read(localComputerProvider).error,
        isA<DshHttpException>().having((e) => e.statusCode, 'status', 400),
      );
      expect(host.hostOwnsTray, isFalse);
      expect(controller.connection, isNull);
      expect(calls.where((method) => method == 'trayInit'), hasLength(1));
      await Future<void>.delayed(const Duration(milliseconds: 150));
      expect(registrations, hasLength(2));
      legacy = false;
      registerStatus = 200;
      unawaited(controller.retry());
      await waitFor(container, (state) => state.phase == ThisComputerPhase.ready);
      expect(host.hostOwnsTray, isTrue);
      expect(calls, containsAllInOrder(['trayInit', 'trayDestroy']));
    });

    test('late $engine register-ui rejection cannot take the tray from a newer Rust connection', () async {
      final host = createHost();
      final container = await connected(host);
      final controller = container.read(localComputerProvider.notifier);
      final started = Completer<void>(), release = Completer<void>();
      legacy = engine == 'Node';
      registerStatus = 400;
      beforeRegisterReply = () {
        started.complete();
        return release.future;
      };
      final stale = controller.retry();
      await started.future.timeout(const Duration(seconds: 3));
      if (legacy) expect(calls, contains('GET /dsh-go/v1/agent-host?ping=1'));
      legacy = false;
      beforeRegisterReply = null;
      registerStatus = 200;
      unawaited(controller.retry());
      await waitFor(container, (state) => state.hostEpoch == 2);
      final current = controller.connection;
      release.complete();
      await stale;
      expect(controller.connection, same(current));
      expect(host.hostOwnsTray, isTrue);
      expect(calls, isNot(contains('trayInit')));
    });
  }

  test('late pair success cannot revive a Rust connection after register-ui 400', () async {
    final container = await connected(createHost());
    final controller = container.read(localComputerProvider.notifier);
    final pairing = controller.pair();
    await pairStarted.future.timeout(const Duration(seconds: 3));
    registerStatus = 400;
    await disconnect();
    await waitFor(container, (state) => state.phase == ThisComputerPhase.failed);
    expect(
      container.read(localComputerProvider).error,
      isA<DshHttpException>().having((e) => e.statusCode, 'status', 400),
    );
    expect(controller.connection, isNull);

    releasePair.complete();
    await pairing;
    expect(container.read(localComputerProvider).phase, ThisComputerPhase.failed);
    expect(controller.connection, isNull);
  });

  test('late pair success cannot replace the reconnected gateway', () async {
    final container = await connected(createHost());
    final controller = container.read(localComputerProvider.notifier);
    final pairing = controller.pair();
    await pairStarted.future.timeout(const Duration(seconds: 3));
    await disconnect();
    await waitFor(container, (state) => state.hostEpoch == 2);
    final reconnected = container.read(localComputerProvider);

    releasePair.complete();
    await pairing;
    expect(container.read(localComputerProvider), same(reconnected));
  });

  test('SSE disconnect followed by transient register-ui 503 recovers', () async {
    final container = await connected(createHost());
    beforeProbe = () async => registerStatus = registrations.length == 1 ? 503 : 200;
    await disconnect();
    await waitFor(container, (state) => state.hostEpoch == 2);
    expect(registrations, hasLength(3));
    expect(calls, isNot(contains('trayInit')));
  });

  test('reusing a host from another installation blocks elevation even during the reconnect probe', () async {
    runningProgram = (File('${home.path}/other/dsh-agent-host.exe')..createSync(recursive: true)).path;
    final host = createHost();
    final container = await connected(host);
    final controller = container.read(localComputerProvider.notifier);
    expect(host.program, isNull);
    expect((await controller.allowFirewall()).code, 'invalid_program');
    final probing = Completer<void>();
    final resume = Completer<void>();
    beforeProbe = () {
      probing.complete();
      return resume.future;
    };
    await disconnect();
    await probing.future.timeout(const Duration(seconds: 3));
    try {
      expect(controller.connection, isNull);
      expect(host.program, isNull);
      expect((await controller.allowFirewall()).code, 'invalid_program');
    } finally {
      resume.complete();
    }
    await waitFor(container, (state) => state.hostEpoch == 2);
    expect((await controller.allowFirewall()).code, 'invalid_program');
    expect(calls, isNot(contains('allowFirewall')));
  });

  test('Windows program comparison normalizes case and separators', () {
    final reported = executable.resolveSymbolicLinksSync().toUpperCase().replaceAll(r'\', '/');
    expect(matchingRustProgram(executable.path, reported), executable.path);
    expect(matchingRustProgram(executable.path, null), isNull);
  }, skip: !Platform.isWindows);

  Future<void> initWindow() async {
    SharedPreferences.setMockInitialValues({
      'desktop.window_bounds': ['1', '2', '900', '630'],
    });
    const screen = MethodChannel('dev.leanflutter.plugins/screen_retriever');
    messenger.setMockMethodCallHandler(
      screen,
      (call) async => {
        'displays': [
          {
            'id': 'primary',
            'size': {'width': 1920.0, 'height': 1080.0},
          },
        ],
      },
    );
    addTearDown(() => messenger.setMockMethodCallHandler(screen, null));
    await window.init(deferTray: true);
  }

  test('register-ui rejection restores the deferred Flutter tray and close hides the UI', () async {
    await initWindow();
    final host = createHost();
    running(host);
    registerStatus = 400;
    final container = ProviderContainer(
      overrides: [
        ...thisComputerOverrides(window: window),
        localHostProvider.overrideWithValue(host),
      ],
    );
    addTearDown(container.dispose);
    final failed = Completer<void>();
    container.listen(thisComputerProvider, (_, next) {
      if (next.phase == ThisComputerPhase.failed) failed.complete();
    });
    await failed.future.timeout(const Duration(seconds: 3));
    expect(host.hostOwnsTray, isFalse);
    expect(calls, containsAllInOrder(['POST /dsh-go/v1/host', 'trayInit']));
    window.close();
    await closed.future;
    expect(calls.last, 'hide');
  });

  test('legacy Node 400 restores the deferred Flutter tray and close hides the UI', () async {
    final name = Platform.isWindows ? 'dsh-agent-host.exe' : 'dsh-agent-host';
    final bundled = File('${home.path}/data/host/$name')..createSync(recursive: true);
    final host = createHost(bundled: true);
    expect(host.place.bundledRustHost, bundled.path);
    legacy = true;
    endpoint = {'url': 'http://127.0.0.1:${server.port}', 'token': 'fixture'};
    registerStatus = 400;
    running(host);
    await initWindow();
    expect(window.isTrayReady, isFalse);
    final container = ProviderContainer(
      overrides: [
        ...thisComputerOverrides(window: window),
        localHostProvider.overrideWithValue(host),
      ],
    );
    addTearDown(container.dispose);
    final failed = Completer<ThisComputer>();
    container.listen(thisComputerProvider, (_, next) {
      if (next.phase == ThisComputerPhase.failed) failed.complete(next);
    });
    final state = await failed.future.timeout(const Duration(seconds: 3));
    expect(state.error, isA<DshHttpException>().having((e) => e.statusCode, 'status', 400));
    expect(host.hostOwnsTray, isFalse);
    expect(registrations.single, {'action': 'register-ui', 'executable': host.uiExecutable});
    expect(
      calls,
      containsAllInOrder([
        'GET /dsh-go/v1/host',
        'GET /dsh-go/v1/agent-host?ping=1',
        'POST /dsh-go/v1/host',
        'trayInit',
      ]),
    );
    expect(calls.where((call) => call == 'trayInit'), hasLength(1));
    expect(window.isTrayReady, isTrue);
    window.onWindowClose();
    await closed.future;
    expect(calls.last, 'hide');
    expect(calls, isNot(contains('destroy')));
    expect(calls, isNot(contains('exit 0')));
  });

  test('stalled isMaximized and setPreventClose still flush drafts and exit once', () async {
    await initWindow();
    messenger.setMockMethodCallHandler(manager, (call) async {
      calls.add(call.method);
      if (call.method == 'isMaximized' || call.method == 'setPreventClose') return Completer<bool>().future;
      return false;
    });
    await window.setHostTray(true, flushDrafts: () async => calls.add('draft'));
    await window.quit().timeout(const Duration(seconds: 6));
    await window.quit();
    expect(calls, containsAllInOrder(['isMaximized', 'draft', 'setPreventClose', 'destroy', 'exit 0']));
    expect(calls.where((call) => call == 'exit 0'), hasLength(1));
  });

  test('stalled trayDestroy and destroy still exit after setPreventClose throws', () async {
    await window.debugInitTray();
    messenger.setMockMethodCallHandler(native, (call) async {
      calls.add(call.method);
      return Completer<void>().future;
    });
    messenger.setMockMethodCallHandler(manager, (call) async {
      calls.add(call.method);
      if (call.method == 'hide') return;
      if (call.method == 'setPreventClose') throw PlatformException(code: 'closed');
      return Completer<void>().future;
    });
    await window.quit().timeout(const Duration(seconds: 6));
    expect(calls, containsAllInOrder(['trayDestroy', 'setPreventClose', 'destroy', 'exit 0']));
  });

  test('draft StateError cannot block exit', () async {
    await window.setHostTray(true, flushDrafts: () => throw StateError('write failed'));
    await window.quit();
    await window.quit();
    expect(calls, containsAllInOrder(['destroy', 'exit 0']));
  });

  test('stalled draft flush has a bounded wait', () async {
    await window.setHostTray(true, flushDrafts: () => Completer<void>().future);
    await window.quit().timeout(const Duration(seconds: 3));
    expect(calls, containsAllInOrder(['destroy', 'exit 0']));
  });

  test('quit waits for a successful asynchronous draft write', () async {
    final started = Completer<void>();
    final write = Completer<void>();
    await window.setHostTray(
      true,
      flushDrafts: () async {
        started.complete();
        await write.future;
        calls.add('saved');
      },
    );
    final quit = window.quit();
    await started.future;
    expect(calls, isNot(contains('destroy')));
    write.complete();
    await quit;
    expect(calls, containsAllInOrder(['saved', 'destroy', 'exit 0']));
  });

  test('legacy Node still reads and writes the Runner login item', () async {
    await initWindow();
    legacy = true;
    endpoint = {'url': 'http://127.0.0.1:${server.port}', 'token': 'fixture'};
    await connected(createHost());
    expect(window.hostOwnsTray.value, isFalse);
    expect(calls, contains('getAutoStart'));
    expect(await window.setAutoStart(false), isTrue);
    expect(calls, contains('setAutoStart'));
    expect(window.autoStart.value, isFalse);
  }, skip: !Platform.isWindows);

  test('visible Rust stop offers manual retry but never creates a Runner login item', () async {
    await initWindow();
    final host = createHost();
    final container = await connected(host);
    messenger.setMockMethodCallHandler(manager, (call) async => call.method == 'isVisible');
    File('${host.place.data.path}/stopped.json').writeAsStringSync('{}');
    await disconnect();
    await waitFor(container, (state) => state.phase == ThisComputerPhase.failed);
    await expectLater(container.read(localComputerProvider.notifier).place(), throwsA(isA<LocalHostException>()));
    expect(await window.setAutoStart(true), isFalse);
    expect(calls, isNot(contains('getAutoStart')));
    expect(calls, isNot(contains('setAutoStart')));
    expect(calls, isNot(contains('destroy')));
  });

  final rustBinary = Platform.environment['DSH_TEST_RUST_HOST'];
  test('isolated Rust daemon explicit stop closes the hidden UI over the live SSE watch', () async {
    await initWindow();
    executable = File(rustBinary!).copySync('${home.path}/dsh-agent-host.exe');
    File('${home.path}/desktop ui.exe').createSync();
    final host = createHost();
    final container = ProviderContainer(
      overrides: [
        localHostProvider.overrideWithValue(host),
        localComputerProvider.overrideWith(() => LocalComputerController(window: window)),
      ],
    );
    addTearDown(() async {
      container.dispose();
      if (File('${host.place.data.path}/host.json').existsSync()) await host.stop();
    });
    await waitFor(container, (state) => state.phase == ThisComputerPhase.ready);
    expect(window.hostOwnsTray.value, isTrue);
    window.close();
    await pumpEventQueue();
    expect(closed.isCompleted, isFalse);
    final result = await Process.run(executable.path, ['stop', '--data', host.place.data.path]);
    expect(result.exitCode, 0);
    await closed.future.timeout(const Duration(seconds: 3));
    expect(File('${host.place.data.path}/stopped.json').existsSync(), isTrue);
    expect(File('${host.place.data.path}/host.json').existsSync(), isFalse);
    expect(calls, containsAllInOrder(['hide', 'isVisible', 'destroy', 'exit 0']));
    expect(calls, isNot(contains('trayInit')));
  }, skip: !Platform.isWindows || rustBinary == null);

  test('Host status, settings, focus and writes share autostart without using the Runner', () async {
    await initWindow();
    autoStart = true;
    await connected(createHost());
    expect(window.autoStart.value, isTrue);
    autoStart = false;
    await window.onWindowFocus();
    expect(window.autoStart.value, isFalse);
    expect(await window.setAutoStart(true), isTrue);
    expect(registrations.last, {'action': 'autostart', 'on': true});
    expect(autoStart, isTrue);
    autoStart = false;
    await window.refreshHostAutoStart();
    expect(window.autoStart.value, isFalse);
    registerStatus = 500;
    expect(await window.setAutoStart(true), isFalse);
    expect(window.autoStart.value, isFalse);
    expect(calls, isNot(contains('getAutoStart')));
    expect(calls, isNot(contains('setAutoStart')));
  });

  for (final mode in [TrayCloseMode.instant, TrayCloseMode.smart]) {
    test('native Quit exits hidden ${mode.name} UI without retrying discovery or stopping twice', () async {
      await initWindow();
      expect(window.trayCloseMode.value, TrayCloseMode.smart);
      final host = createHost();
      final container = await connected(host);
      await window.setTrayCloseMode(mode);
      final prefs = await SharedPreferences.getInstance();
      expect(prefs.getString('desktop.tray_close_mode'), mode.name);
      window.onBeforeQuit = () async => calls.add('stop');
      window.close();
      await pumpEventQueue();
      expect(calls, contains('hide'));
      expect(calls, isNot(contains('destroy')));
      File('${host.place.data.path}/stopped.json').writeAsStringSync('{}');
      await disconnect();
      await closed.future.timeout(const Duration(seconds: 2));
      await container.read(localComputerProvider.notifier).retry().timeout(const Duration(seconds: 1));
      expect(calls.where((c) => c == 'GET /dsh-go/v1/host'), hasLength(1));
      expect(calls, isNot(contains('stop')));
      expect(calls, isNot(contains('trayInit')));
      expect(calls, containsAllInOrder(['getBounds', 'destroy', 'exit 0']));
    });
  }

  test('smart tells Rust to skip the exiting UI before destroying the window', () async {
    await initWindow();
    await connected(createHost());
    window.debugTrayReleaseDelay = const Duration(milliseconds: 5);
    window.close();
    await closed.future.timeout(const Duration(seconds: 2));
    expect(registrations.last, {'action': 'ui-exiting', 'pid': pid});
    expect(calls.lastIndexOf('POST /dsh-go/v1/host'), lessThan(calls.indexOf('destroy')));
  });

  test('eco skips trayInit and flushes drafts and bounds before process exit', () async {
    final host = createHost();
    running(host);
    final container = ProviderContainer(
      overrides: [
        ...thisComputerOverrides(window: window),
        localHostProvider.overrideWithValue(host),
      ],
    );
    addTearDown(container.dispose);
    await initWindow();
    final controller = container.read(thisComputerProvider.notifier) as LocalComputerController;
    await controller.place();
    container.read(draftStoreProvider.notifier).save('chat', 'unsent', []);
    await window.setTrayCloseMode(TrayCloseMode.eco);
    window.onBeforeQuit = () async => calls.add('stop');
    window.onWindowClose();
    await closed.future;
    expect(registrations.last, {'action': 'ui-exiting', 'pid': pid});
    expect(calls, isNot(contains('trayInit')));
    expect(calls, isNot(contains('stop')));
    expect(calls, containsAllInOrder(['hide', 'destroy', 'exit 0']));
    expect(calls, containsAllInOrder(['setPreventClose', 'getBounds', 'destroy', 'exit 0']));
    final prefs = await SharedPreferences.getInstance();
    expect(prefs.getString(DraftStore.preferenceKey), contains('unsent'));
    expect(prefs.getStringList('desktop.window_bounds'), ['12.0', '14.0', '960.0', '650.0']);
  });

  test('Flutter-owned tray is created once and close hides the UI', () async {
    await window.setHostTray(false, flushDrafts: () async {});
    await window.setHostTray(false, flushDrafts: () async {});
    window.close();
    await closed.future;
    expect(calls, ['getRenderMode', 'trayInit', 'hide']);
  });

  test('controller passes the active Rust program to the firewall channel', () async {
    executable = File('${home.path}/data/host/dsh-agent-host.exe')..createSync(recursive: true);
    final host = createHost();
    running(host);
    final container = ProviderContainer(
      overrides: [
        localHostProvider.overrideWithValue(host),
        windowsFirewallProvider.overrideWithValue(const WindowsFirewallChannel(isWindows: true)),
      ],
    );
    addTearDown(container.dispose);
    final controller = container.read(localComputerProvider.notifier);
    await controller.place();
    await controller.allowFirewall();
    expect(calls, containsAllInOrder(['allowFirewall', executable.path]));
  });

  test('both Windows elevation boundaries enforce the same two bundle paths', () {
    final cpp = File('windows/runner/firewall_elevation.cpp').readAsStringSync();
    final runner = File('windows/runner/flutter_window.cpp').readAsStringSync();
    expect(cpp, contains(r'\\data\\host\\dsh-agent-host.exe'));
    expect(cpp, contains(r'\\data\\node\\node.exe'));
    expect(cpp, contains('FILE_ATTRIBUTE_REPARSE_POINT'));
    for (final source in [cpp, runner]) {
      expect(source, contains('ValidateHostProgramPath(raw_program, exe_path)'));
    }
  });
}

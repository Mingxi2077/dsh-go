import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:dsh_app/desktop/local_computer.dart';
import 'package:dsh_app/desktop/this_computer.dart';
import 'package:dsh_client/dsh_client.dart' show AgentHostApi, DshHttpException;
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  final release = File(
    Platform.environment['DSH_TEST_RUST_HOST'] ?? '../runtime/agent-host-rust/target/release/dsh-agent-host.exe',
  );
  test(
    'Release: restart and crash reconnect, explicit stop stays down until manual retry',
    () async {
      final home = Directory.systemTemp.createTempSync('Rust 主机 ');
      final data = Directory('${home.path}/data');
      final binary = release.copySync('${home.path}/dsh-agent-host.exe');
      final host = LocalHost(
        place: LocalHostPlace(home: home, dataRoot: data, environment: {'DSH_GO_RUST_HOST': binary.path, 'PATH': ''}),
        uiExecutable: Platform.resolvedExecutable,
        loadPackage: () => fail('unexpected Node fallback'),
      );
      final container = ProviderContainer(overrides: [localHostProvider.overrideWithValue(host)]);
      Future<void> stop() async {
        final result = await Process.run(binary.path, ['stop', '--data', data.path]);
        expect(result.exitCode, 0, reason: result.stderr as String);
      }

      addTearDown(() async {
        container.dispose();
        await stop();
        home.deleteSync(recursive: true);
      });
      final controller = container.read(localComputerProvider.notifier);
      Future<int> ready(int epoch) async {
        final state = container.read(localComputerProvider);
        if (state.hostEpoch < epoch) {
          final up = Completer<void>();
          final subscription = container.listen(localComputerProvider, (_, next) {
            if (next.phase == ThisComputerPhase.ready && next.hostEpoch >= epoch && !up.isCompleted) up.complete();
          });
          await up.future.timeout(const Duration(seconds: 15));
          subscription.close();
        }
        final status = await controller.connection!.get('/dsh-go/v1/host');
        final info = jsonDecode(status.text) as Map<String, dynamic>;
        expect(File(info['executable'] as String).resolveSymbolicLinksSync(), binary.resolveSymbolicLinksSync());
        expect(host.hostOwnsTray, isTrue);
        return info['pid'] as int;
      }

      final first = await ready(1);
      await controller.connection!.agentHostPing();
      final other = Directory('${home.path}/other/data/host')..createSync(recursive: true);
      binary.copySync('${other.path}/dsh-agent-host.exe');
      final otherPlace = LocalHostPlace(home: home, dataRoot: data, exeDir: other.parent.parent);
      LocalHost fromOtherBundle(String ui) =>
          LocalHost(place: otherPlace, uiExecutable: ui, loadPackage: () => fail('unexpected Node fallback'));
      final missing = fromOtherBundle('${home.path}/missing.exe');
      await expectLater(missing.ensure(), throwsA(isA<DshHttpException>().having((e) => e.statusCode, 'status', 400)));
      expect(missing.hostOwnsTray, isFalse);
      final reused = fromOtherBundle(Platform.resolvedExecutable);
      expect((await reused.ensure()).port, (await controller.place()).port);
      expect(reused.program, isNull);
      expect(await ready(1), first);
      for (final action in ['restart', 'restart-idle']) {
        final epoch = container.read(localComputerProvider).hostEpoch;
        final before = await ready(epoch);
        await controller.connection!.postJson('/dsh-go/v1/host', {'action': action});
        expect(await ready(epoch + 1), isNot(before));
      }
      final victim = await ready(3);
      expect(victim, isNot(first));
      expect(Process.killPid(victim, ProcessSignal.sigkill), isTrue);
      final recovered = await ready(4);
      expect(recovered, isNot(victim));
      // Stop inside the two-second reconnect delay, before another daemon can answer.
      expect(Process.killPid(recovered, ProcessSignal.sigkill), isTrue);
      await Future<void>.delayed(const Duration(milliseconds: 500));
      expect(controller.connection, isNull);
      await stop();
      final marker = File('${data.path}/stopped.json');
      expect(marker.existsSync(), isTrue);
      await Future<void>.delayed(const Duration(seconds: 5));
      expect(controller.connection, isNull);
      expect(container.read(localComputerProvider).phase, ThisComputerPhase.failed);
      expect(host.hostOwnsTray, isFalse);
      unawaited(controller.retry());
      await ready(5);
      expect(marker.existsSync(), isFalse);
      await stop();
      await Future<void>.delayed(const Duration(seconds: 5));
      expect(File('${data.path}/host.json').existsSync(), isFalse);
      expect(controller.connection, isNull);
      expect(container.read(localComputerProvider).phase, ThisComputerPhase.failed);
      unawaited(controller.retry());
      await ready(6);
      expect(File('${data.path}/stopped.json').existsSync(), isFalse);
      await controller.connection!.postJson('/dsh-go/v1/agent-host', {'action': 'stop'});
      await Future<void>.delayed(const Duration(seconds: 5));
      expect(controller.connection, isNull);
      expect(File('${data.path}/host.json').existsSync(), isFalse);
    },
    skip: !Platform.isWindows || !release.existsSync(),
    timeout: const Timeout(Duration(seconds: 80)),
  );
}

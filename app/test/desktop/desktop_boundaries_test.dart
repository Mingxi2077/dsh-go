import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:dsh_app/desktop/native/files_channel.dart';
import 'package:dsh_app/desktop/window.dart';
import 'package:dsh_app/remote/ssh/local_forward.dart';
import 'package:dsh_app/state/computers_state.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:shared_preferences/shared_preferences.dart';
import 'package:shared_preferences_platform_interface/shared_preferences_platform_interface.dart';

import '../remote/support/fake_ssh.dart';

class _Blocked extends FakeChannel {
  final first = Completer<void>();
  final credit = Completer<void>();
  final second = Completer<void>();

  @override
  Future<void> write(List<int> bytes) async {
    if (!first.isCompleted) {
      first.complete();
      await credit.future;
    } else {
      second.complete();
    }
  }
}

class _Refused extends InMemorySharedPreferencesStore {
  _Refused(super.data) : super.withData();
  bool fail = false;

  @override
  Future<bool> setValue(String type, String key, Object value) async {
    if (fail) throw const FileSystemException('full');
    return false;
  }
}

void main() {
  test('a saved title bar must stay usable on the remaining display', () {
    const screen = Rect.fromLTWH(0, 0, 1920, 1080);
    bool reachable(double x, double y) => DesktopWindow.reachable(Rect.fromLTWH(x, y, 960, 720), screen);
    expect(reachable(0, -100), isFalse);
    expect(reachable(-840, -16), isTrue);
    expect(reachable(-841, 0), isFalse);
    expect(reachable(0, -17), isFalse);
    expect(reachable(0, 1040), isFalse);
  });

  test('concurrent downloads keep the original, extension and actual numbered paths', () async {
    final folder = await Directory.systemTemp.createTemp('desktop-download-');
    addTearDown(() => folder.delete(recursive: true));
    final source = await File('${folder.path}/source').writeAsString('new');
    for (final name in ['report.v1.PDF', 'README', '.config']) {
      final original = await File('${folder.path}/$name').writeAsString('old');
      final paths = await Future.wait([saveDownload(source, folder, name), saveDownload(source, folder, name)]);
      final stem = name == 'report.v1.PDF' ? 'report.v1' : name;
      final ext = name.substring(stem.length);
      expect(
        paths.map((path) => File(path).uri.pathSegments.last),
        unorderedEquals(['$stem (1)$ext', '$stem (2)$ext']),
      );
      expect(await original.readAsString(), 'old');
      for (final path in paths) {
        expect(await File(path).readAsString(), 'new');
      }
    }
  });

  test('a stalled tunnel stops reading TCP and can be dropped while paused', () async {
    for (final drop in [false, true]) {
      final channel = _Blocked();
      final forward = await LocalForwarder.bind(() async => channel);
      addTearDown(forward.close);
      final socket = await Socket.connect(InternetAddress.loopbackIPv4, forward.port);
      addTearDown(socket.destroy);
      socket.add([1]);
      await channel.first.future;
      socket.add([2]);
      await socket.flush();
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(channel.second.isCompleted, isFalse);
      if (drop) forward.dropConnections();
      channel.credit.complete();
      if (drop) {
        await Future<void>.delayed(Duration.zero);
        expect(channel.destroyed, isTrue);
        expect(channel.second.isCompleted, isFalse);
      } else {
        await channel.second.future.timeout(const Duration(seconds: 2));
      }
    }
  });

  test('refused and throwing writes do not publish a rename or removal', () async {
    SharedPreferences.setMockInitialValues({});
    final previous = SharedPreferencesStorePlatform.instance;
    final store = _Refused({
      'flutter.${ComputersController.prefsKey}': jsonEncode([
        {'name': 'desk', 'key': base64Url.encode(List.filled(32, 0))},
      ]),
    });
    SharedPreferencesStorePlatform.instance = store;
    addTearDown(() {
      SharedPreferences.resetStatic();
      SharedPreferencesStorePlatform.instance = previous;
    });
    final container = ProviderContainer();
    addTearDown(container.dispose);
    final controller = container.read(computersProvider.notifier);
    await controller.ready;
    final desk = container.read(computersProvider).computers.single;
    await expectLater(controller.rename(desk.id, 'other'), throwsStateError);
    store.fail = true;
    await expectLater(controller.remove(desk.id), throwsA(isA<FileSystemException>()));
    expect(container.read(computersProvider).computers.single, same(desk));
  });
}

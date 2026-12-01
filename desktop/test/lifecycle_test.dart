import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:jlu_drcom/jlu_drcom.dart';
import 'package:jlu_drcom_app/controller.dart';
import 'package:jlu_drcom_app/main.dart';

void main() {
  late Directory tempDir;
  late ConfigStore store;
  late String flagPath;

  setUp(() {
    tempDir = Directory.systemTemp.createTempSync('drcom-desktop-test-');
    store = ConfigStore(path: '${tempDir.path}${Platform.pathSeparator}config.json');
    store.save(AppConfig());
    flagPath = '${tempDir.path}${Platform.pathSeparator}core-shutdown.flag';
  });

  tearDown(() {
    if (tempDir.existsSync()) {
      tempDir.deleteSync(recursive: true);
    }
  });

  test('drcomd /status 标记 shutting_down 时触发退出请求', () async {
    int polls = 0;
    final controller = DrcomController(
      store: store,
      coreShutdownFlagPath: flagPath,
      coreStatusFetcher: () async {
        polls++;
        if (polls == 1) {
          return <String, Object?>{
            'state': 'online',
            'online': true,
            'pid': 1234,
            'shutting_down': false,
          };
        }
        return <String, Object?>{
          'state': 'online',
          'online': true,
          'pid': 1234,
          'shutting_down': true,
          'shutdown_reason': 'tray_quit',
        };
      },
    );

    await controller.pollCoreStatus();
    expect(controller.coreDetected, isTrue);
    expect(controller.coreShutdownRequested, isFalse);

    await controller.pollCoreStatus();
    expect(controller.coreShutdownRequested, isTrue);
    expect(controller.coreShutdownReason, 'tray_quit');
    controller.dispose();
  });

  test('drcomd 消失且存在新鲜 core-shutdown.flag 时触发退出请求', () async {
    bool alive = true;
    final controller = DrcomController(
      store: store,
      coreShutdownFlagPath: flagPath,
      coreStatusFetcher: () async {
        if (!alive) return null;
        return <String, Object?>{
          'state': 'online',
          'online': true,
          'pid': 5566,
          'shutting_down': false,
        };
      },
    );

    await controller.pollCoreStatus();
    expect(controller.coreDetected, isTrue);

    alive = false;
    File(flagPath).writeAsStringSync(
      jsonEncode(<String, Object?>{
        'intentional': true,
        'reason': 'api_shutdown',
        'pid': 5566,
        'timestamp': DateTime.now().millisecondsSinceEpoch / 1000.0,
      }),
    );

    await controller.pollCoreStatus();
    expect(controller.coreShutdownRequested, isTrue);
    expect(controller.coreShutdownReason, 'api_shutdown');
    controller.dispose();
  });

  test('drcomd 意外崩溃（无主动退出标记）不关闭 UI 并记录错误', () async {
    bool alive = true;
    final controller = DrcomController(
      store: store,
      coreShutdownFlagPath: flagPath,
      coreStatusFetcher: () async {
        if (!alive) return null;
        return <String, Object?>{
          'state': 'online',
          'online': true,
          'pid': 7788,
          'shutting_down': false,
        };
      },
    );

    await controller.pollCoreStatus();
    expect(controller.coreDetected, isTrue);

    alive = false;
    await controller.pollCoreStatus();
    expect(controller.coreShutdownRequested, isFalse);
    expect(controller.error, contains('意外退出'));
    controller.dispose();
  });

  test('忽略来自旧进程或过期时间戳的 core-shutdown.flag', () async {
    bool alive = true;
    final controller = DrcomController(
      store: store,
      coreShutdownFlagPath: flagPath,
      coreStatusFetcher: () async {
        if (!alive) return null;
        return <String, Object?>{
          'state': 'online',
          'online': true,
          'pid': 9001,
          'shutting_down': false,
        };
      },
    );

    await controller.pollCoreStatus();
    alive = false;
    File(flagPath).writeAsStringSync(
      jsonEncode(<String, Object?>{
        'intentional': true,
        'reason': 'tray_quit',
        'pid': 1001,
        'timestamp': DateTime.now().millisecondsSinceEpoch / 1000.0,
      }),
    );

    await controller.pollCoreStatus();
    expect(controller.coreShutdownRequested, isFalse);
    expect(controller.error, contains('意外退出'));
    controller.dispose();
  });

  testWidgets('DrcomRoot 收到核心主动退出通知后调用退出回调且崩溃时不退出',
      (WidgetTester tester) async {
    bool shuttingDown = false;
    bool alive = true;
    int exitCount = 0;

    final controller = DrcomController(
      store: store,
      coreShutdownFlagPath: flagPath,
      watchNativeCore: false,
      coreStatusFetcher: () async {
        if (!alive) return null;
        return <String, Object?>{
          'state': 'online',
          'online': true,
          'pid': 3210,
          'shutting_down': shuttingDown,
          'shutdown_reason': shuttingDown ? 'tray_quit' : '',
        };
      },
    );

    await tester.pumpWidget(
      DrcomRoot(
        controller: controller,
        enableNativePlugins: false,
        onCoreShutdownExit: () async {
          exitCount++;
        },
      ),
    );
    await tester.pump();

    await controller.pollCoreStatus();
    await tester.pump();
    expect(exitCount, 0);

    // 模拟意外掉线（无关闭标记）：不应触发退出
    alive = false;
    await controller.pollCoreStatus();
    await tester.pump();
    expect(exitCount, 0);

    // 恢复连接后，模拟托盘退出（shutting_down: true）：应触发退出回调
    alive = true;
    await controller.pollCoreStatus();
    shuttingDown = true;
    await controller.pollCoreStatus();
    await tester.pump();
    expect(exitCount, 1);
    expect(find.text('核心已退出'), findsOneWidget);

    await tester.pumpWidget(const SizedBox.shrink());
    controller.dispose();
  });
}

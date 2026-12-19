import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fusionplay_android_flutter/backend/native_app_controller.dart';
import 'package:fusionplay_android_flutter/main.dart';
import 'package:fusionplay_android_flutter/models/app_state.dart';
import 'package:fusionplay_android_flutter/theme/fusion_theme.dart';
import 'package:fusionplay_android_flutter/ui/airplay_sync_control.dart';

const _runtime = MethodChannel('com.fusionplay.android/runtime');
final _slider = find.byKey(const ValueKey('airplay-sync-slider'));

Future<List<int>> _openSettings(
  WidgetTester tester, {
  AppSettings settings = const AppSettings(),
}) async {
  // At this size the landscape settings drawer uses its minimum width.
  tester.view.physicalSize = const Size(1200, 600);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.resetPhysicalSize);
  addTearDown(tester.view.resetDevicePixelRatio);
  final controller = NativeAppController()
    ..state = AppState(initialized: true, settings: settings);
  addTearDown(controller.dispose);
  final writes = <int>[];
  final messenger = tester.binding.defaultBinaryMessenger;
  messenger.setMockMethodCallHandler(_runtime, (call) async {
    expect(call.method, 'setAirPlaySyncOffsetMs');
    final offset = call.arguments['value'] as int;
    writes.add(offset);
    return {
      'initialized': true,
      'settings': {'airPlaySyncOffsetMs': offset},
    };
  });
  addTearDown(() => messenger.setMockMethodCallHandler(_runtime, null));
  await tester.pumpWidget(
    MaterialApp(
      theme: fusionTheme(),
      home: ListenableBuilder(
        listenable: controller,
        builder: (context, _) =>
            FusionPlayHome(controller: controller, state: controller.state),
      ),
    ),
  );
  await tester.pump();
  await tester.sendKeyEvent(LogicalKeyboardKey.contextMenu);
  await tester.pumpAndSettle();
  return writes;
}

void main() {
  testWidgets('拖动时预览，松手后只提交一次，随后可精调和恢复自动', (tester) async {
    final writes = await _openSettings(tester);
    await Scrollable.ensureVisible(tester.element(_slider), alignment: .5);
    await tester.pumpAndSettle();
    expect(find.text('自动 · 0 ms'), findsOneWidget);
    final drag = await tester.startGesture(tester.getCenter(_slider));
    await drag.moveBy(const Offset(-40, 0));
    await tester.pump();
    await drag.moveBy(const Offset(-20, 0));
    await tester.pump();
    final preview = tester.widget<Slider>(_slider).value.round();
    expect(preview, lessThan(0));
    expect(preview % 5, 0);
    expect(find.text('提前 ${-preview} ms'), findsOneWidget);
    expect(writes, isEmpty);
    await drag.up();
    await tester.pumpAndSettle();
    expect(writes, [preview]);
    await tester.tap(find.text('延后'));
    await tester.pumpAndSettle();
    expect(writes.last, preview + 5);
    await tester.tap(find.text('恢复自动'));
    await tester.pumpAndSettle();
    expect(writes.last, 0);
    expect(tester.widget<Slider>(_slider).value, 0);
  });

  testWidgets('遥控器左右键可从上次微调值继续调整，确认键归零', (tester) async {
    final writes = await _openSettings(
      tester,
      settings: const AppSettings(airPlaySyncOffsetMs: 995),
    );
    for (final key in [
      LogicalKeyboardKey.arrowDown,
      LogicalKeyboardKey.arrowDown,
      LogicalKeyboardKey.arrowRight,
      LogicalKeyboardKey.arrowRight,
    ]) {
      await tester.sendKeyEvent(key);
      await tester.pumpAndSettle();
    }
    expect(find.text('延后 1000 ms'), findsOneWidget);
    expect(find.text('可提前的时间取决于已缓冲的音频。'), findsOneWidget);
    expect(writes, [1000]);
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowLeft);
    await tester.pumpAndSettle();
    await tester.sendKeyEvent(LogicalKeyboardKey.select);
    await tester.pumpAndSettle();
    expect(writes, [1000, 995, 0]);
    expect(find.text('自动 · 0 ms'), findsOneWidget);
  });

  testWidgets('仅在设置提前超过 100 ms 时提示实时流和缓冲流的不同限制', (tester) async {
    final writes = await _openSettings(
      tester,
      settings: const AppSettings(airPlaySyncOffsetMs: -100),
    );
    await Scrollable.ensureVisible(tester.element(_slider), alignment: .5);
    await tester.pumpAndSettle();
    const limits = '实时流最多提前 100 ms。\n缓冲流的提前量取决于已收到的音频。';
    expect(find.text(limits), findsNothing);
    await tester.tap(find.text('提前'));
    await tester.pumpAndSettle();
    expect(find.text(limits), findsOneWidget);
    expect(find.text('提前 105 ms'), findsOneWidget);
    await tester.tap(find.text('延后'));
    await tester.pumpAndSettle();
    expect(find.text(limits), findsNothing);
    expect(find.text('可提前的时间取决于已缓冲的音频。'), findsOneWidget);
    expect(writes, [-105, -100]);
  });

  testWidgets('关闭 AirPlay 时不显示微调，也不清除已存的微调值', (tester) async {
    final writes = await _openSettings(
      tester,
      settings: const AppSettings(
        airPlayEnabled: false,
        airPlaySyncOffsetMs: -80,
      ),
    );
    expect(_slider, findsNothing);
    expect(writes, isEmpty);
  });

  testWidgets('连续微调不被上次设置的延迟回复覆盖', (tester) async {
    final pending = <Completer<void>>[];
    final writes = <int>[];
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: AirPlaySyncControl(
            enabled: true,
            offsetMs: 0,
            onCommit: (ms) {
              writes.add(ms);
              final response = Completer<void>();
              pending.add(response);
              return response.future;
            },
          ),
        ),
      ),
    );
    for (final label in ['提前', '提前', '延后']) {
      await tester.tap(find.text(label));
      await tester.pump();
    }
    expect(writes, [-5, -10, -5]);
    pending.first.complete();
    await tester.pump();
    expect(find.text('提前 5 ms'), findsOneWidget);
    pending[1].complete();
    pending.last.complete();
    await tester.pumpAndSettle();
  });
}

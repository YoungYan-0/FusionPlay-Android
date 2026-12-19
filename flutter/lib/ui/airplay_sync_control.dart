import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

import '../models/app_state.dart';
import '../theme/fusion_theme.dart';
import 'g2_shape.dart';
import 'remote_focus.dart';

class AirPlaySyncControl extends StatefulWidget {
  const AirPlaySyncControl({
    super.key,
    required this.offsetMs,
    required this.enabled,
    required this.onCommit,
  });

  final int offsetMs;
  final bool enabled;
  final Future<void> Function(int) onCommit;

  @override
  State<AirPlaySyncControl> createState() => _AirPlaySyncControlState();
}

class _AirPlaySyncControlState extends State<AirPlaySyncControl> {
  static const _limit = AppSettings.maxAirPlaySyncOffsetMs;
  static const _step = 5;
  // Realtime playback retains 20 ms of its 120 ms audio queue.
  static const _realtimeAdvanceLimitMs = 100;
  int? _dragMs;
  int? _pendingMs;
  int _request = 0;

  int get _value => _dragMs ?? _pendingMs ?? widget.offsetMs;

  String _label(int ms) {
    if (ms == 0) return '自动 · 0 ms';
    return '${ms < 0 ? '提前' : '延后'} ${ms.abs()} ms';
  }

  @override
  void didUpdateWidget(AirPlaySyncControl oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (!widget.enabled) _dragMs = null;
  }

  Future<void> _commit(int value) async {
    if (!widget.enabled) return;
    final next = value.clamp(-_limit, _limit).toInt();
    if (next == (_pendingMs ?? widget.offsetMs)) {
      if (_dragMs != null) setState(() => _dragMs = null);
      return;
    }
    // Keep repeated key presses relative to the last request while Android
    // saves it. A slow response must not undo a newer drag.
    final request = ++_request;
    setState(() {
      _dragMs = null;
      _pendingMs = next;
    });
    try {
      await widget.onCommit(next);
    } finally {
      if (mounted && _request == request) setState(() => _pendingMs = null);
    }
  }

  @override
  Widget build(BuildContext context) {
    final value = _value;
    final canReset = widget.enabled && value != 0;
    const shape = G2ContinuousBorder(radius: 18);
    return Padding(
      padding: const EdgeInsets.symmetric(horizontal: 12),
      child: RemoteFocusFrame(
        enabled: widget.enabled,
        shape: shape,
        onActivate: () => _commit(0),
        shortcuts: const {
          SingleActivator(LogicalKeyboardKey.arrowLeft): RemoteAdjustIntent(-1),
          SingleActivator(LogicalKeyboardKey.arrowRight): RemoteAdjustIntent(1),
        },
        actions: {
          RemoteAdjustIntent: CallbackAction<RemoteAdjustIntent>(
            onInvoke: (intent) {
              _commit(_value + intent.delta.toInt() * _step);
              return null;
            },
          ),
        },
        child: Material(
          shape: shape,
          color: SettingsStyle.inputBackground,
          child: Padding(
            padding: const EdgeInsets.fromLTRB(8, 4, 8, 12),
            child: Column(
              children: [
                Padding(
                  padding: const EdgeInsets.only(left: 8),
                  child: Row(
                    children: [
                      const Expanded(
                        child: Text(
                          '同步微调',
                          style: FusionTypography.semiBoldStyle,
                        ),
                      ),
                      TextButton.icon(
                        onPressed: canReset ? () => _commit(0) : null,
                        icon: const Icon(Icons.restart_alt_rounded, size: 18),
                        label: const Text('恢复自动'),
                      ),
                    ],
                  ),
                ),
                Semantics(
                  label: 'AirPlay 同步微调',
                  hint: '向左提前，向右延后',
                  child: SliderTheme(
                    data: SliderTheme.of(context).copyWith(
                      trackHeight: 5,
                      inactiveTrackColor: FusionColors.outlineVariant,
                      tickMarkShape: SliderTickMarkShape.noTickMark,
                      showValueIndicator: ShowValueIndicator.never,
                    ),
                    child: Stack(
                      alignment: Alignment.center,
                      children: [
                        const SizedBox(
                          width: 2,
                          height: 14,
                          child: ColoredBox(color: FusionColors.outline),
                        ),
                        Slider(
                          key: const ValueKey('airplay-sync-slider'),
                          min: -_limit.toDouble(),
                          max: _limit.toDouble(),
                          divisions: 2 * _limit ~/ _step,
                          value: value.toDouble(),
                          semanticFormatterCallback: (ms) => _label(ms.round()),
                          onChanged: widget.enabled
                              ? (ms) => setState(() => _dragMs = ms.round())
                              : null,
                          onChangeEnd: widget.enabled
                              ? (ms) => _commit(ms.round())
                              : null,
                        ),
                      ],
                    ),
                  ),
                ),
                Row(
                  children: [
                    TextButton.icon(
                      onPressed: widget.enabled && value > -_limit
                          ? () => _commit(_value - _step)
                          : null,
                      icon: const Icon(Icons.remove_rounded, size: 18),
                      label: const Text('提前'),
                    ),
                    Expanded(
                      child: FittedBox(
                        fit: BoxFit.scaleDown,
                        child: Text(
                          _label(value),
                          style: FusionTypography.semiBoldStyle.copyWith(
                            fontSize: 16,
                          ),
                        ),
                      ),
                    ),
                    TextButton.icon(
                      onPressed: widget.enabled && value < _limit
                          ? () => _commit(_value + _step)
                          : null,
                      iconAlignment: IconAlignment.end,
                      icon: const Icon(Icons.add_rounded, size: 18),
                      label: const Text('延后'),
                    ),
                  ],
                ),
                Text(
                  value < -_realtimeAdvanceLimitMs
                      ? '实时流最多提前 $_realtimeAdvanceLimitMs ms。\n缓冲流的提前量取决于已收到的音频。'
                      : '可提前的时间取决于已缓冲的音频。',
                  textAlign: TextAlign.center,
                  style: const TextStyle(
                    fontSize: 12,
                    color: SettingsStyle.secondaryText,
                  ),
                ),
              ],
            ),
          ),
        ),
      ),
    );
  }
}

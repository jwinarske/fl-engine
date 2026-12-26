// An app told when its frames were built and drawn, through
// `SchedulerBinding.addTimingsCallback`.
//
// It draws thirty frames, builds one of them slowly, and then draws nothing
// more: the last of the timings come all the same, a second after at the
// most. Told of them all it says what it heard and stops listening, and
// draws one more. Listening again soon after, it is not told of that one,
// which an engine that had gone on taking timings would still have to tell.
import 'dart:async';
import 'dart:ui' show FramePhase, FrameTiming, PlatformDispatcher;

import 'package:flutter/scheduler.dart';
import 'package:flutter/widgets.dart';

const _frames = 30;
const _slow = Duration(milliseconds: 25);

final _timings = <FrameTiming>[];
final _frame = ValueNotifier<int>(0);
late final Timer _alive;
var _reports = 0;

/// The number of the last frame drawn, once it is.
int? _last;

void main() {
  // Something to wait for: a run ends once nothing is left to happen.
  _alive = Timer.periodic(const Duration(milliseconds: 50), (timer) {
    // Not for good, where the timings do not come.
    if (timer.tick >= 200) timer.cancel();
  });
  WidgetsFlutterBinding.ensureInitialized();
  SchedulerBinding.instance.addTimingsCallback(_told);
  runApp(const App());
}

void _told(List<FrameTiming> timings) {
  _reports++;
  _timings.addAll(timings);
  final last = _last;
  if (last == null || _timings.last.frameNumber < last) return;
  SchedulerBinding.instance.removeTimingsCallback(_told);

  var ordered = true, numbered = true;
  for (var i = 0; i < _timings.length; i++) {
    final t = _timings[i];
    var last = 0;
    for (final phase in FramePhase.values) {
      final at = t.timestampInMicroseconds(phase);
      ordered &= at >= last;
      last = at;
    }
    if (i > 0) {
      numbered &= t.frameNumber == _timings[i - 1].frameNumber + 1;
      ordered &= t.timestampInMicroseconds(FramePhase.rasterFinish) >
          _timings[i - 1].timestampInMicroseconds(FramePhase.rasterFinish);
    }
  }
  final slow = _timings.where((t) => t.buildDuration >= _slow).length;
  final drawn = _timings.where((t) => t.rasterDuration > Duration.zero).length;
  final wall = DateTime.now().microsecondsSinceEpoch -
      _timings.last.timestampInMicroseconds(FramePhase.rasterFinishWallTime);
  // ignore: avoid_print
  print('timings: first=${_timings.first.frameNumber} '
      'last=${_timings.last.frameNumber} count=${_timings.length} '
      'batched=${_reports < _timings.length} ordered=$ordered '
      'numbered=$numbered slow=${slow > 0} drawn=${drawn > 0} '
      'wall=${wall >= 0 && wall < 60000000}');
  _frame.value++;
  var after = 0;
  Timer(const Duration(milliseconds: 300), () {
    SchedulerBinding.instance
        .addTimingsCallback((timings) => after += timings.length);
  });
  Timer(const Duration(milliseconds: 1500), () {
    // ignore: avoid_print
    print('after: $after');
    _alive.cancel();
  });
}

class App extends StatefulWidget {
  const App({super.key});

  @override
  State<App> createState() => _AppState();
}

class _AppState extends State<App> with SingleTickerProviderStateMixin {
  late final Ticker _ticker;

  @override
  void initState() {
    super.initState();
    _ticker = createTicker((_) {
      _frame.value++;
      if (_frame.value >= _frames) {
        _ticker.stop();
        _last = PlatformDispatcher.instance.frameData.frameNumber;
      }
    })
      ..start();
  }

  @override
  void dispose() {
    _ticker.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return ValueListenableBuilder<int>(
      valueListenable: _frame,
      builder: (context, frame, _) {
        if (frame == 10) {
          final since = Stopwatch()..start();
          while (since.elapsed < _slow) {}
        }
        return ColoredBox(color: Color(0xFF000000 + frame * 8));
      },
    );
  }
}

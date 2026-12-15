// dart:developer's Timeline: each call first asks the VM whether the timeline
// is on.
import 'dart:developer';

void main() {
  Timeline.startSync('sync');
  Timeline.finishSync();
  Timeline.instantSync('instant');
  final task = TimelineTask()..start('task');
  task.finish();
  print('timeline=${Timeline.timeSync('timed', () => 42)}');
}

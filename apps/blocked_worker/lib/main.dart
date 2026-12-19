// A worker thread of the VM's busy as the app ends: in a call that does not
// return, as a name lookup with no network does not for many seconds (opening
// the pipe BLOCKED_WORKER, which no one writes to), or writing 4 MiB to the
// pipe WRITING_WORKER.
import 'dart:io';
import 'dart:typed_data';
import 'dart:ui';

int _frame = 0;

void main() {
  final String? pipe = Platform.environment['BLOCKED_WORKER'];
  final String? file = Platform.environment['WRITING_WORKER'];
  if (pipe != null) {
    File(pipe).open().then((_) => print('opened'));
  }
  final RandomAccessFile? out = file == null ? null : File(file).openSync(mode: FileMode.write);
  final Uint8List bytes = Uint8List(file == null ? 0 : 4 << 20);
  PlatformDispatcher.instance.onBeginFrame = (_) {
    // The run ends with the tenth.
    if (++_frame == 10) {
      out?.writeFrom(bytes);
    }
    final PictureRecorder recorder = PictureRecorder();
    Canvas(recorder).drawColor(const Color(0xFF204060), BlendMode.src);
    PlatformDispatcher.instance.views.first.render(
      (SceneBuilder()..addPicture(Offset.zero, recorder.endRecording())).build(),
    );
    PlatformDispatcher.instance.scheduleFrame();
  };
  PlatformDispatcher.instance.scheduleFrame();
}

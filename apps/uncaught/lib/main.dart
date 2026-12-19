// Exceptions left uncaught, from each way the engine calls the app: it is
// told of each and goes on, and PlatformDispatcher.onError has them first.
import 'dart:async';
import 'dart:typed_data';
import 'dart:ui';

int _frame = 0;
int _drawn = 0;

void _draw(Duration _) {
  _frame++;
  final PictureRecorder recorder = PictureRecorder();
  Canvas(recorder).drawColor(const Color(0xFF204060), BlendMode.src);
  final Scene scene = (SceneBuilder()..addPicture(Offset.zero, recorder.endRecording())).build();
  PlatformDispatcher.instance.views.first.render(scene);
  PlatformDispatcher.instance.scheduleFrame();
  switch (_frame) {
    case 1:
      throw StateError('in a frame');
    case 2:
      // Those after one that throws are run all the same, and in the frame.
      scheduleMicrotask(() => throw StateError('in a microtask of a frame'));
      scheduleMicrotask(() => print('microtask after it, drawn: $_drawn'));
    case 3:
      Timer.run(() {
        Future<void>.error(StateError('in a timer'), StackTrace.current);
        scheduleMicrotask(() => print('microtask after the timer\'s, frame $_frame'));
      });
    case 6:
      // Answered by the engine, and thrown from the answer.
      PlatformDispatcher.instance.sendPlatformMessage('fl/nobody', null, (ByteData? _) {
        throw StateError('in a reply');
      });
    case 9:
      PlatformDispatcher.instance.onError = (Object error, StackTrace stack) {
        scheduleMicrotask(() => print('microtask of onError'));
        print('onError: $error ${error.runtimeType} ${stack.toString().contains('_draw')}');
        return _frame < 12;
      };
      throw StateError('handled');
    case 12:
      throw StateError('not handled');
    case 13:
      PlatformDispatcher.instance.onError = (Object error, StackTrace stack) => throw 'onError itself';
      throw StateError('twice');
  }
}

/// The generated registrant's stand-in, called before `main`.
@pragma('vm:entry-point')
class _PluginRegistrant {
  @pragma('vm:entry-point')
  static void register() => throw StateError('in a plugin');
}

void main() {
  // In every frame, which is never rendered.
  if (PlatformDispatcher.instance.views.first.physicalSize.width == 32) {
    PlatformDispatcher.instance.onBeginFrame = (Duration _) {
      PlatformDispatcher.instance.scheduleFrame();
      throw StateError('in every frame');
    };
    PlatformDispatcher.instance.scheduleFrame();
    return;
  }
  channelBuffers.setListener('fl/throws', (ByteData? _, PlatformMessageResponseCallback callback) {
    callback(null);
    throw StateError('in a message');
  });
  PlatformDispatcher.instance.onDrawFrame = () => _drawn++;
  PlatformDispatcher.instance.onBeginFrame = _draw;
  PlatformDispatcher.instance.scheduleFrame();
  throw StateError('in main');
}

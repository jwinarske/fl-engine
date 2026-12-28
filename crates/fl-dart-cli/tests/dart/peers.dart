// Objects with a native field, for the peers test to attach values to: what
// dart:ui's wrapper classes are.
import 'dart:isolate';
import 'dart:nativewrappers';

base class Wrapper extends NativeFieldWrapperClass1 {}

/// What an application may make of a class it can extend.
@pragma('vm:deeply-immutable')
final class Shared extends Wrapper {}

base class Holder extends Wrapper {
  final Wrapper held = Wrapper();
}

/// And of any other: the VM looks at the fields of the marked class alone.
@pragma('vm:deeply-immutable')
final class SharedHolder extends Holder {}

@pragma('vm:entry-point')
final Wrapper disposed = Wrapper();

@pragma('vm:entry-point')
final Wrapper kept = Wrapper();

@pragma('vm:entry-point')
final Wrapper weightless = Wrapper();

@pragma('vm:entry-point')
final Wrapper own = Wrapper();

/// Whether the VM takes [message] for another isolate. It looks at the whole
/// of it as it is sent, whoever is to get it.
bool _sends(Object message) {
  final RawReceivePort port = RawReceivePort();
  try {
    port.sendPort.send(message);
    return true;
  } on ArgumentError {
    return false;
  } finally {
    port.close();
  }
}

@pragma('vm:entry-point')
final String sendable = <Object>[
  <int>[1],
  Wrapper(),
  <Object>[Wrapper()],
  Shared(),
  SharedHolder(),
].map((Object m) => _sends(m) ? 'sent' : 'refused').join(' ');

void main() {}

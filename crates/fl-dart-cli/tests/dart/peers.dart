// Objects with a native field, for the peers test to attach values to: what
// dart:ui's wrapper classes are.
import 'dart:nativewrappers';

base class Wrapper extends NativeFieldWrapperClass1 {}

@pragma('vm:entry-point')
final Wrapper disposed = Wrapper();

@pragma('vm:entry-point')
final Wrapper kept = Wrapper();

@pragma('vm:entry-point')
final Wrapper weightless = Wrapper();

void main() {}

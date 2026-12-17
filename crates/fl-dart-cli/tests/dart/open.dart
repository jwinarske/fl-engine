// `DynamicLibrary.open` of the library named, as the system's loader finds
// it: by a path, or by a bare name where the loader looks. Uses only
// dart:ffi, so the program needs no packages.
import 'dart:ffi';

void main(List<String> args) {
  final DynamicLibrary library;
  try {
    library = DynamicLibrary.open(args[0]);
  } on ArgumentError {
    print('not found');
    return;
  }
  print('found, ${args[1]}: ${library.providesSymbol(args[1])}');
}

// An app that is told when memory is short, and goes on drawing (#343).
//
// Its first frames draw many glyphs at several sizes, which the glyph cache
// keeps; the rest draw one short line. When the embedder says memory is
// short the framework calls `didHaveMemoryPressure`, which is printed, and
// the cache lets go of all but the short line's glyphs: the frames after
// are to look as they would have without.
import 'package:flutter/scheduler.dart';
import 'package:flutter/widgets.dart';

void main() => runApp(const App());

class App extends StatefulWidget {
  const App({super.key});

  @override
  State<App> createState() => _AppState();
}

class _AppState extends State<App>
    with WidgetsBindingObserver, SingleTickerProviderStateMixin {
  late final Ticker _ticker;
  int _frame = 0;
  int _pressures = 0;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addObserver(this);
    _ticker = createTicker((_) => setState(() => _frame++))..start();
  }

  @override
  void dispose() {
    _ticker.dispose();
    WidgetsBinding.instance.removeObserver(this);
    super.dispose();
  }

  @override
  void didHaveMemoryPressure() {
    _pressures++;
    // ignore: avoid_print
    print('pressure $_pressures');
  }

  @override
  Widget build(BuildContext context) {
    const black = Color(0xFF000000);
    const many = 'The quick brown fox jumps over the lazy dog 0123456789 '
        'THE QUICK BROWN FOX JUMPS OVER THE LAZY DOG !?&@#%';
    return Directionality(
      textDirection: TextDirection.ltr,
      child: ColoredBox(
        color: const Color(0xFFFFFFFF),
        child: Center(
          child: _frame < 3
              ? Column(
                  mainAxisSize: MainAxisSize.min,
                  children: [
                    for (final size in const [14.0, 22.0, 31.0, 44.0])
                      Text(many,
                          style: TextStyle(color: black, fontSize: size)),
                  ],
                )
              : const Text('still drawing',
                  style: TextStyle(color: black, fontSize: 48)),
        ),
      ),
    );
  }
}

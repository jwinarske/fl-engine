// A page that stays, with a small box moving over it: little of each frame
// is not as it was in the one before (#335). The page has text, smoothed
// edges and a color seen through, so that what is drawn again over it is
// told from what was there.
import 'package:flutter/widgets.dart';

void main() => runApp(const SmallChange());

class SmallChange extends StatefulWidget {
  const SmallChange({super.key});

  @override
  State<SmallChange> createState() => _SmallChangeState();
}

class _SmallChangeState extends State<SmallChange>
    with SingleTickerProviderStateMixin {
  late final AnimationController _controller = AnimationController(
    vsync: this,
    duration: const Duration(seconds: 1),
  )..repeat(reverse: true);

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return Directionality(
      textDirection: TextDirection.ltr,
      child: Stack(
        children: [
          const Positioned.fill(child: RepaintBoundary(child: _Page())),
          Positioned.fill(
            child: AnimatedBuilder(
              animation: _controller,
              builder: (context, box) => Align(
                alignment: Alignment(_controller.value * 2 - 1, 0),
                child: box,
              ),
              child: Container(
                width: 24,
                height: 24,
                decoration: BoxDecoration(
                  color: const Color(0xA0D04020),
                  borderRadius: BorderRadius.circular(7),
                ),
              ),
            ),
          ),
        ],
      ),
    );
  }
}

class _Page extends StatelessWidget {
  const _Page();

  @override
  Widget build(BuildContext context) {
    return ColoredBox(
      color: const Color(0xFFF2EFE6),
      child: Column(
        children: [
          for (var i = 0; i < 8; i++)
            Text(
              'Line $i of a page that stays as it is',
              style: TextStyle(
                fontSize: 16,
                color: Color.fromARGB(255, 20 * i, 60, 160 - 10 * i),
              ),
            ),
        ],
      ),
    );
  }
}

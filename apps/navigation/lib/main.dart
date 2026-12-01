// A second page pushed once the first frame is drawn, under the default
// MaterialPageRoute. On Linux that is ZoomPageTransitionsBuilder, which
// snapshots the pages it moves with OffsetLayer.toImageSync, as most apps'
// first push does.
import 'package:flutter/material.dart';

void main() => runApp(const MaterialApp(home: First()));

class First extends StatefulWidget {
  const First({super.key});

  @override
  State<First> createState() => _FirstState();
}

class _FirstState extends State<First> {
  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      print('pushed');
      Navigator.of(context).push(MaterialPageRoute<void>(builder: (_) => const Second()));
    });
  }

  @override
  Widget build(BuildContext context) =>
      const Scaffold(body: ColoredBox(color: Color(0xFF2196F3), child: SizedBox.expand()));
}

class Second extends StatelessWidget {
  const Second({super.key});

  @override
  Widget build(BuildContext context) {
    print('second page built');
    return const Scaffold(body: ColoredBox(color: Color(0xFFFF9800), child: SizedBox.expand()));
  }
}

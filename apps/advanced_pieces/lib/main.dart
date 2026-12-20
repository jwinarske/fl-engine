// Glyphs and sprites of one call that overlap, in advanced blend modes, for
// fl-engine's app lane to hold against the stock engine's golden. The tree is
// in advanced_pieces.dart.
import 'package:flutter/widgets.dart';

import 'advanced_pieces.dart';

Future<void> main() async {
  WidgetsFlutterBinding.ensureInitialized();
  await loadFonts();
  runApp(AdvancedPieces(sprite: await halfSprite()));
}

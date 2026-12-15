import 'package:flutter_test/flutter_test.dart' as flutter_test;

/// flutter_test's `testWidgets`, without the semantics tree it asks for by
/// default, which fl-engine does not have.
void testWidgets(String description, flutter_test.WidgetTesterCallback body) =>
    flutter_test.testWidgets(description, body, semanticsEnabled: false);

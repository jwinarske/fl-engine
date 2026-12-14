// flutter_scene's scenes, drawn through Flutter GPU in a 4x3 grid. Nothing
// moves and nothing depends on the clock. With [prepare] awaited first, nothing
// loads later either, so one frame is the whole picture, the same frame on
// fl-engine and on the stock engine's flutter_tester.
import 'package:flutter/widgets.dart';
import 'package:flutter_scene/scene.dart';
import 'package:vector_math/vector_math.dart' as vm;

/// One cell: a scene and the camera it is seen from.
typedef Cell = ({Scene scene, Camera camera});

/// What the cells need before the first draw: the default light's rougher
/// levels filtered at once, not one a frame after the first, and SMAA's
/// tables loaded, or the first draw goes without it.
Future<void> prepare() async {
  EnvironmentMap.synchronousRadiancePrefilter = true;
  await Scene.preload(smaa: true, physicalMaterials: false);
}

/// A scene at the high quality tier, which anti-aliases with MSAA. The tier
/// is otherwise the platform's: medium, with FXAA, on Linux, which both
/// engines report here. Pinned so the cells draw under MSAA whatever runs
/// them.
Scene _scene() => Scene()..renderQuality.tier = RenderQualityTier.high;

PerspectiveCamera _camera() => PerspectiveCamera(
      position: vm.Vector3(3, 2, 4),
      target: vm.Vector3(0, 0, 0),
    );

Node _cuboid(vm.Vector4 color, double metallic, double roughness) {
  final material = PhysicallyBasedMaterial()
    ..baseColorFactor = color
    ..metallicFactor = metallic
    ..roughnessFactor = roughness
    ..vertexColorWeight = 0.0;
  return Node(mesh: Mesh(CuboidGeometry(vm.Vector3(1, 1, 1)), material))
    ..localTransform = vm.Matrix4.rotationY(0.6) * vm.Matrix4.rotationX(0.3);
}

/// A rough red cuboid under the default image-based light.
Cell rough() {
  final scene = _scene()..add(_cuboid(vm.Vector4(0.85, 0.30, 0.20, 1), 0.1, 0.5));
  return (scene: scene, camera: _camera());
}

/// A polished metal cuboid, which shows the environment it reflects.
Cell metal() {
  final scene = _scene()..add(_cuboid(vm.Vector4(0.95, 0.95, 0.95, 1), 1.0, 0.15));
  return (scene: scene, camera: _camera());
}

/// A cuboid over a plane, lit by a sun that casts its shadow there.
Cell shadow() {
  final scene = _scene();
  scene.add(
    Node()
      ..addComponent(
        DirectionalLightComponent.aimed(
          DirectionalLight(castsShadow: true, shadowMaxDistance: 20),
          vm.Vector3(-0.4, -1.0, -0.35),
        ),
      ),
  );
  scene.add(
    Node(
      mesh: Mesh(
        PlaneGeometry(width: 3, depth: 3),
        PhysicallyBasedMaterial()
          ..baseColorFactor = vm.Vector4(0.78, 0.78, 0.80, 1)
          ..metallicFactor = 0
          ..roughnessFactor = 0.9
          ..vertexColorWeight = 0,
      ),
    ),
  );
  scene.add(
    _cuboid(vm.Vector4(0.85, 0.45, 0.25, 1), 0, 0.6)
      ..localTransform = vm.Matrix4.translation(vm.Vector3(0, 1, 0)) *
          vm.Matrix4.rotationY(0.6),
  );
  final camera = PerspectiveCamera(
    position: vm.Vector3(2.6, 2.4, 3.0),
    target: vm.Vector3(0, 0.25, 0),
  );
  return (scene: scene, camera: camera);
}

/// Unlit spheres going back into fog.
Cell fog() {
  final scene = _scene();
  scene.fog
    ..enabled = true
    ..color = vm.Vector3(0.55, 0.65, 0.80)
    ..density = 0.25;
  for (var i = 0; i < 4; i++) {
    scene.add(
      Node(
        mesh: Mesh(
          SphereGeometry(radius: 0.5),
          UnlitMaterial()..baseColorFactor = vm.Vector4(0.9, 0.5, 0.1, 1),
        ),
      )..localTransform = vm.Matrix4.translation(vm.Vector3(i - 1.5, 0, -2.5 * i)),
    );
  }
  return (scene: scene, camera: PerspectiveCamera(position: vm.Vector3(0, 0.5, 4)));
}

/// A point light and a spot light, colored, over a plane.
Cell lights() {
  final scene = _scene();
  scene.add(
    Node(
      mesh: Mesh(
        PlaneGeometry(width: 4, depth: 4),
        PhysicallyBasedMaterial()
          ..baseColorFactor = vm.Vector4(0.7, 0.7, 0.7, 1)
          ..metallicFactor = 0
          ..roughnessFactor = 0.7
          ..vertexColorWeight = 0,
      ),
    ),
  );
  scene.add(
    Node()
      ..localTransform = vm.Matrix4.translation(vm.Vector3(-0.8, 0.6, 0.4))
      ..addComponent(
        PointLightComponent(
          PointLight(color: vm.Vector3(1, 0.3, 0.2), intensity: 4, range: 4),
        ),
      ),
  );
  scene.add(
    Node()
      ..localTransform = vm.Matrix4.translation(vm.Vector3(0.9, 2, 0))
      ..addComponent(
        SpotLightComponent(
          SpotLight(
            color: vm.Vector3(0.2, 0.5, 1),
            direction: vm.Vector3(0, -1, 0),
            intensity: 40,
            innerConeAngle: 0.2,
            outerConeAngle: 0.5,
          ),
        ),
      ),
  );
  final camera = PerspectiveCamera(
    position: vm.Vector3(0, 3, 3.5),
    target: vm.Vector3(0, 0, 0),
  );
  return (scene: scene, camera: camera);
}

/// Spheres from polished to rough, metal above and dielectric below.
Cell roughness() {
  final scene = _scene();
  for (var row = 0; row < 2; row++) {
    for (var i = 0; i < 4; i++) {
      scene.add(
        Node(
          mesh: Mesh(
            SphereGeometry(radius: 0.3),
            PhysicallyBasedMaterial()
              ..baseColorFactor = vm.Vector4(0.9, 0.75, 0.3, 1)
              ..metallicFactor = row == 0 ? 1.0 : 0.0
              ..roughnessFactor = 0.1 + 0.3 * i
              ..vertexColorWeight = 0,
          ),
        )..localTransform =
            vm.Matrix4.translation(vm.Vector3(i * 0.7 - 1.05, 0.35 - row * 0.7, 0)),
      );
    }
  }
  return (scene: scene, camera: PerspectiveCamera(position: vm.Vector3(0, 0, 4.2)));
}

/// Emissive spheres bright enough to bloom. The glow tints the whole cell,
/// so it is checked by how far its pixels differ, not by how much is drawn.
Cell bloom() {
  final scene = _scene();
  scene.postProcess.bloom
    ..enabled = true
    ..threshold = 1.0
    ..intensity = 0.4;
  for (var i = 0; i < 3; i++) {
    scene.add(
      Node(
        mesh: Mesh(
          SphereGeometry(radius: 0.35),
          PhysicallyBasedMaterial()
            ..baseColorFactor = vm.Vector4(0.1, 0.1, 0.1, 1)
            ..emissiveFactor = vm.Vector4(
              [6.0, 0.5, 0.5][i],
              [0.5, 6.0, 0.5][i],
              [0.5, 0.5, 6.0][i],
              1,
            )
            ..vertexColorWeight = 0,
        ),
      )..localTransform = vm.Matrix4.translation(vm.Vector3(i - 1.0, 0, 0)),
    );
  }
  return (scene: scene, camera: PerspectiveCamera(position: vm.Vector3(0, 0, 7)));
}

/// A grid of instanced cuboids, each its own color.
Cell instances() {
  final scene = _scene();
  final mesh = InstancedMesh(
    geometry: CuboidGeometry(vm.Vector3(0.3, 0.3, 0.3)),
    // Each instance's color reaches the shader as a vertex color.
    material: PhysicallyBasedMaterial()
      ..metallicFactor = 0
      ..roughnessFactor = 0.5
      ..vertexColorWeight = 1,
  );
  for (var x = 0; x < 5; x++) {
    for (var z = 0; z < 5; z++) {
      mesh.addInstance(
        vm.Matrix4.translation(vm.Vector3(x * 0.5 - 1, 0, z * 0.5 - 1)) *
            vm.Matrix4.rotationY(0.3 * (x + z)),
        color: vm.Vector4(x / 4, 0.4, z / 4, 1),
      );
    }
  }
  scene.add(Node()..addComponent(InstancedMeshComponent(mesh)));
  return (scene: scene, camera: _camera());
}

/// A fence of thin pale bars at a slant, close up, anti-aliased by [mode]:
/// edges are much of the cell, so how each kind resolves them shows.
Cell fence(AntiAliasingMode mode) {
  final scene = _scene()..antiAliasingMode = mode;
  final material = UnlitMaterial()..baseColorFactor = vm.Vector4(0.95, 0.95, 0.9, 1);
  for (var i = 0; i < 9; i++) {
    scene.add(
      Node(mesh: Mesh(CuboidGeometry(vm.Vector3(0.04, 2.4, 0.04)), material))
        ..localTransform = vm.Matrix4.translation(vm.Vector3(i * 0.22 - 0.88, 0, 0)) *
            vm.Matrix4.rotationZ(0.35),
    );
  }
  return (scene: scene, camera: PerspectiveCamera(position: vm.Vector3(0, 0, 2.2)));
}

/// A cuboid over a plane under a spot light that casts its shadow there.
Cell spotShadow() {
  final scene = _scene();
  scene.add(
    Node(
      mesh: Mesh(
        PlaneGeometry(width: 3, depth: 3),
        PhysicallyBasedMaterial()
          ..baseColorFactor = vm.Vector4(0.75, 0.78, 0.8, 1)
          ..metallicFactor = 0
          ..roughnessFactor = 0.8
          ..vertexColorWeight = 0,
      ),
    ),
  );
  scene.add(
    _cuboid(vm.Vector4(0.3, 0.6, 0.85, 1), 0, 0.5)
      ..localTransform = vm.Matrix4.translation(vm.Vector3(0, 0.5, 0)) *
          vm.Matrix4.rotationY(0.4),
  );
  scene.add(
    Node()
      ..localTransform = vm.Matrix4.translation(vm.Vector3(-1.2, 2.5, 0.8))
      ..addComponent(
        SpotLightComponent(
          SpotLight(
            color: vm.Vector3(1, 0.95, 0.85),
            direction: vm.Vector3(1.2, -2.5, -0.8).normalized(),
            intensity: 30,
            innerConeAngle: 0.3,
            outerConeAngle: 0.6,
            castsShadow: true,
          ),
        ),
      ),
  );
  final camera = PerspectiveCamera(
    position: vm.Vector3(2.6, 2.4, 3.0),
    target: vm.Vector3(0, 0.25, 0),
  );
  return (scene: scene, camera: camera);
}

/// The cells, in reading order, [columns] to a row.
List<Cell> cells() => [
      rough(),
      metal(),
      shadow(),
      fog(),
      lights(),
      roughness(),
      instances(),
      spotShadow(),
      bloom(),
      fence(AntiAliasingMode.msaa),
      fence(AntiAliasingMode.fxaa),
      fence(AntiAliasingMode.smaa),
    ];

/// Cells to a row.
const columns = 4;

/// The grid: each cell's scene drawn into its cell of the view.
class Scenes extends StatelessWidget {
  const Scenes({super.key, required this.cells});

  final List<Cell> cells;

  @override
  Widget build(BuildContext context) => CustomPaint(
        painter: _Painter(cells, View.of(context).devicePixelRatio),
        size: Size.infinite,
      );
}

class _Painter extends CustomPainter {
  _Painter(this.cells, this.pixelRatio);

  final List<Cell> cells;

  /// The view's, given to flutter_scene, which otherwise reads the engine's
  /// own view: flutter_tester's is 3 whatever the test's view says.
  final double pixelRatio;

  @override
  void paint(Canvas canvas, Size size) {
    final rows = (cells.length / columns).ceil();
    final w = size.width / columns, h = size.height / rows;
    for (var i = 0; i < cells.length; i++) {
      final rect = Rect.fromLTWH((i % columns) * w, (i ~/ columns) * h, w, h);
      // A dark ground, so what the scene leaves clear shows as dark and a
      // pale or missing draw stands out.
      canvas.drawRect(rect, Paint()..color = const Color(0xFF202428));
      cells[i].scene.render(
        cells[i].camera,
        canvas,
        viewport: rect,
        pixelRatio: pixelRatio,
      );
    }
  }

  @override
  bool shouldRepaint(_Painter old) =>
      old.cells != cells || old.pixelRatio != pixelRatio;
}

// sample.dart
class Greeter {
  final String name;
  Greeter(this.name);

  String greet({bool loud = false}) {
    final greeting = 'Hello, $name';
    return loud ? greeting.toUpperCase() : greeting;
  }
}

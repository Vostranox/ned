// sample.scala
package sample

case class Point(x: Int, y: Int)

object Greeter {
  def greet(name: String, loud: Boolean = false): String = {
    val greeting = s"Hello, $name"
    if (loud) greeting.toUpperCase else greeting
  }
}

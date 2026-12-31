// sample.kt
package sample

data class Point(val x: Int, val y: Int)

fun greet(name: String, loud: Boolean = false): String {
    val greeting = "Hello, $name"
    return if (loud) greeting.uppercase() else greeting
}

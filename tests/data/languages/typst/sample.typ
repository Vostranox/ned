// sample.typ
#set page(width: 10cm)
= Greeting
Hello, *world*: $x^2 + 1$.
#let greet(name) = [Hello, #name]
#greet("you")

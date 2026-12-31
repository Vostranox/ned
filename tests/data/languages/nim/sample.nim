# A greeting suitable for printing.
type Greeting* = object
  message*: string

proc greet*(): Greeting =
  Greeting(message: "Hello")

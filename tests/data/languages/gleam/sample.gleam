// A greeting suitable for printing.
pub type Greeting {
  Greeting(String)
}

pub fn greet() -> Greeting {
  Greeting("Hello")
}

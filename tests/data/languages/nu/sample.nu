# Greet a visitor by name.
export def greet [name: string] {
  "Hello " + $name
}

export def "greet everyone" [] {
  greet "everyone"
}

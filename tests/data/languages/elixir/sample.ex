# sample.ex
defmodule Sample do
  @moduledoc "A greeter."

  def greet(name, loud \\ false) do
    greeting = "Hello, #{name}"
    if loud, do: String.upcase(greeting), else: greeting
  end
end

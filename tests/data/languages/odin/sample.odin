package sample

// A greeting with a printable message.
Greeting :: struct {
	message: string,
}

greet :: proc() -> Greeting {
	return Greeting{message = "Hello"}
}

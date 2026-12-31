module greetings;

// A greeting suitable for printing.
struct Greeting {
    string message;
}

Greeting greet() {
    return Greeting("Hello");
}

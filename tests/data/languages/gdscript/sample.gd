class_name Greeter
extends Node

# Notify listeners when the greeting changes.
signal greeted(message: String)

func greet() -> String:
	return "Hello"

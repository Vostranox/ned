// sample.swift
import Foundation

struct Point { let x: Int }

func greet(_ name: String, loud: Bool = false) -> String {
    let greeting = "Hello, \(name)"
    return loud ? greeting.uppercased() : greeting
}

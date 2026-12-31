// Sample.cs
using System;

namespace Sample {
    /// <summary>A greeter.</summary>
    public class Greeter {
        private readonly string name = "world";
        public string Greet(int times) => $"Hello, {name} x{times}";
    }
}

// sample.js
/**
 * Greet someone.
 * @param {string} name The name.
 */
export function greet(name, loud = false) {
  const greeting = `Hello, ${name}`;
  return loud ? greeting.toUpperCase() : greeting;
}
class Point { constructor(x) { this.x = x; } }

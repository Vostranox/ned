// sample.ts
interface Named { name: string }
/** Greet someone. */
export function greet<T extends Named>(who: T, loud = false): string {
  const greeting: string = `Hello, ${who.name}`;
  return loud ? greeting.toUpperCase() : greeting;
}
enum Color { Red, Green }

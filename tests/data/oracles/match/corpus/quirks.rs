// Arrows and comparisons pop angle brackets: f<T>(a -> b) and x >= y.
fn apply<T: Fn(u32) -> u32>(f: T, x: u32) -> u32 {
    if x >= 10 { f(x) } else { f(x + 1) }
}

/* A block comment with (brackets [and] {braces}) inside. */
fn strings() -> Vec<&'static str> {
    let a = "a string with ( and [ and {";
    let c = '(';
    vec![a, "closed )", "<tag>"]
}

#[test]
fn test_apply() {
    assert_eq!(apply(|v| v * 2, 3), 8);
}

#[tokio::test]
// A comment between the attribute and the test.
async fn second_test() {
    let pairs = [(1, 2), (3, 4)];
    let _ = pairs.iter().map(|(a, b)| a + b);
}

impl Point {
    pub fn new(x: i32, y: i32) -> Self {
        Self { x, y }
    }
}

struct Point {
    x: i32,
    y: i32,
}

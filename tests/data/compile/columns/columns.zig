export fn f() u32 {
    const s = "é"; const x: u32 = "nope";
    _ = s;
    return x;
}

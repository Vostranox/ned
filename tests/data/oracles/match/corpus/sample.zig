//! Module doc comment for the probe.
const std = @import("std");
const Allocator = std.mem.Allocator;

/// A pane in the workspace.
pub const Pane = struct {
    id: u32,
    name: []const u8,
    kind: Kind = .editor,

    pub const Kind = enum {
        editor,
        terminal,
        agent,
    };

    pub fn init(id: u32, name: []const u8) Pane {
        return .{ .id = id, .name = name };
    }

    pub fn label(self: Pane, buf: []u8) ![]u8 {
        return std.fmt.bufPrint(buf, "{s}-{d}", .{ self.name, self.id });
    }
};

fn sum(values: []const i32) i32 {
    var total: i32 = 0;
    for (values) |v| {
        if (v < 0) {
            continue;
        } else if (v > 1000) {
            total += 1000;
        } else {
            total += v;
        }
    }
    while (total > 100) : (total -= 1) {}
    return total;
}

fn describe(k: Pane.Kind) []const u8 {
    return switch (k) {
        .editor => "editor",
        .terminal, .agent => "other",
    };
}

pub fn main() !void {
    var gpa = std.heap.GeneralPurposeAllocator(.{}){};
    defer _ = gpa.deinit();
    const text =
        \\multi-line "string"
        \\with (parens)
    ;
    const c = 'x';
    const items = [_]i32{ 1, 2, 3 };
    std.debug.print("{s} {c} {d}\n", .{ text, c, sum(&items) });
}

test "sum works" {
    try std.testing.expectEqual(@as(i32, 6), sum(&[_]i32{ 1, 2, 3 }));
}

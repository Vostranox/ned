-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox

-- Preprocessor conditionals leave the surrounding code's indentation rules in effect in each branch.

local t = ned.test
t.area_keys()
t.config [[
  ned.keymap.set("global", "<f12>", "edit.indent_region")
]]

local function after(name, needle)
  local _, last = t.buffer(name):find(needle, 1, true)
  t.lua(("ned.view.current():set_selections({ %d })"):format(last))
end

local function replace(text)
  t.lua(("local b = ned.buffer.current(); b:delete(0, b:len()); b:insert(0, %q)"):format(text))
  t.settle()
end

local function indent_all()
  t.lua "local b = ned.buffer.current(); ned.view.current():set_selections({ { head = 0, mark = b:len() } }, { region = 'active' })"
  t.keys "<f12>"
  t.settle()
end

t.file("hello.cpp", "#ifdef HELLO\nint x = 10;\n#else\n    int x = 20;\n#endif\n")
t.open "hello.cpp"
t.settle()
t.eq(t.lua "return ned.language.of()", "cpp", "C++")
after("hello.cpp", "    int")
t.keys "TAB"
t.settle()
t.expect_text("hello.cpp", "#ifdef HELLO\nint x = 10;\n#else\nint x = 20;\n#endif\n")

after("hello.cpp", "int x = 10;")
t.keys "RET"
t.settle()
t.expect_text("hello.cpp", "#ifdef HELLO\nint x = 10;\n\n#else\nint x = 20;\n#endif\n")
after("hello.cpp", "int x = 20;")
t.keys "RET"
t.settle()
t.expect_text("hello.cpp", "#ifdef HELLO\nint x = 10;\n\n#else\nint x = 20;\n\n#endif\n")

replace(table.concat({
  "#ifndef GUARD_H",
  "#if A",
  "    int a;",
  "#elif B",
  "#ifdef C",
  "        int c;",
  "#else",
  "  int b;",
  "#endif",
  "#endif",
  "void f(void)",
  "{",
  "#ifdef D",
  "int x = 1;",
  "#else",
  "        int x = 2;",
  "#endif",
  "#if E",
  "if (x)",
  "{",
  "y();",
  "}",
  "#endif",
  "    }",
  "#endif",
  "",
}, "\n"))
indent_all()
t.expect_text("hello.cpp", table.concat({
  "#ifndef GUARD_H",
  "#if A",
  "int a;",
  "#elif B",
  "#ifdef C",
  "int c;",
  "#else",
  "int b;",
  "#endif",
  "#endif",
  "void f(void)",
  "{",
  "#ifdef D",
  "    int x = 1;",
  "#else",
  "    int x = 2;",
  "#endif",
  "#if E",
  "    if (x)",
  "    {",
  "        y();",
  "    }",
  "#endif",
  "}",
  "#endif",
  "",
}, "\n"))

replace(table.concat({
  "namespace n {",
  "class Widget",
  "{",
  "public:",
  "#ifdef X",
  "int a;",
  "#else",
  "        int b;",
  "#endif",
  "};",
  "#if Y",
  "    int c;",
  "#endif",
  "}",
  "",
}, "\n"))
indent_all()
t.expect_text("hello.cpp", table.concat({
  "namespace n {",
  "class Widget",
  "{",
  "public:",
  "#ifdef X",
  "    int a;",
  "#else",
  "    int b;",
  "#endif",
  "};",
  "#if Y",
  "int c;",
  "#endif",
  "}",
  "",
}, "\n"))

after("hello.cpp", "    int b;")
t.keys "RET"
t.settle()
t.expect_text("hello.cpp", table.concat({
  "namespace n {",
  "class Widget",
  "{",
  "public:",
  "#ifdef X",
  "    int a;",
  "#else",
  "    int b;",
  "    ",
  "#endif",
  "};",
  "#if Y",
  "int c;",
  "#endif",
  "}",
  "",
}, "\n"))
replace("void g(int x)\n{\n    if (x) {\n#if A\n        a();\n#else\n        b();\n#endif\n        \n}\n")
after("hello.cpp", "#endif\n        ")
t.type "}"
t.settle()
t.expect_text("hello.cpp", "void g(int x)\n{\n    if (x) {\n#if A\n        a();\n#else\n        b();\n#endif\n    }\n}\n")
after("hello.cpp", "        b();")
t.keys "RET"
t.settle()
t.expect_text("hello.cpp",
  "void g(int x)\n{\n    if (x) {\n#if A\n        a();\n#else\n        b();\n        \n#endif\n    }\n}\n")

replace(table.concat({
  "void f(int t)",
  "{",
  "if (t == 0)",
  "a = 1;",
  "#ifdef X",
  "else if (t == 1)",
  "a = 2;",
  "#endif",
  "else",
  "a = 3;",
  "#ifdef SIGBUS",
  "if (init_sigbus ())",
  "#endif",
  "sigaction (SIGBUS, &action, 0);",
  "#ifdef A",
  "retry:",
  "#endif",
  "t++;",
  "#if B",
  "goto retry;",
  "#endif",
  "}",
  "static const int speeds[] = {",
  "    #ifdef B0",
  "0,",
  "  #endif",
  "};",
  "",
}, "\n"))
indent_all()
t.expect_text("hello.cpp", table.concat({
  "void f(int t)",
  "{",
  "    if (t == 0)",
  "        a = 1;",
  "#ifdef X",
  "    else if (t == 1)",
  "        a = 2;",
  "#endif",
  "    else",
  "        a = 3;",
  "#ifdef SIGBUS",
  "    if (init_sigbus ())",
  "#endif",
  "        sigaction (SIGBUS, &action, 0);",
  "#ifdef A",
  "retry:",
  "#endif",
  "    t++;",
  "#if B",
  "    goto retry;",
  "#endif",
  "}",
  "static const int speeds[] = {",
  "#ifdef B0",
  "    0,",
  "#endif",
  "};",
  "",
}, "\n"))

replace(table.concat({
  "#ifdef __cplusplus",
  "extern \"C\" {",
  "#endif",
  "    int lib_init(void);",
  "    struct lib_ctx {",
  "int flags;",
  "    };",
  "#ifdef __cplusplus",
  "}",
  "#endif",
  "extern \"C\" {",
  "        void g(void);",
  "}",
  "",
}, "\n"))
indent_all()
local header = table.concat({
  "#ifdef __cplusplus",
  "extern \"C\" {",
  "#endif",
  "int lib_init(void);",
  "struct lib_ctx {",
  "    int flags;",
  "};",
  "#ifdef __cplusplus",
  "}",
  "#endif",
  "extern \"C\" {",
  "void g(void);",
  "}",
  "",
}, "\n")
t.expect_text("hello.cpp", header)
replace((header:gsub("\nint lib_init", "\n    int lib_init"):gsub("\nvoid g", "\n  void g")))
after("hello.cpp", "    int lib_init")
t.keys "TAB"
t.settle()
after("hello.cpp", "  void g")
t.keys "TAB"
t.settle()
t.expect_text("hello.cpp", header)
after("hello.cpp", "#endif")
t.keys "RET"
t.settle()
after("hello.cpp", "void g(void);")
t.keys "RET"
t.settle()
t.expect_text("hello.cpp", (header:gsub("#endif\nint lib_init", "#endif\n\nint lib_init")
  :gsub("void g%(void%);", "void g(void);\n")))

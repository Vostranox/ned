-- SPDX-License-Identifier: GPL-3.0-or-later
-- Copyright (C) 2026 Vostranox
-- size: 80x24

-- The GitHub Light theme renders the reference Rust source, selection and diff.

local t = ned.test
t.scheme "ned-adv360"
t.lua [[ ned.opt.ui.theme = "github-light" ]]
-- A shortened path would expose the render's random home directory.
t.lua [[ ned.opt.modeline.path = "name" ]]
local home = t.lua [[ return ned.env.get("HOME") ]]
local function write(file, text)
  local f = assert(io.open(home .. "/" .. file, "w"))
  f:write(text)
  f:close()
  return home .. "/" .. file
end
local code = write("look.rs", [=[
// A palette over the neutral base.
use std::collections::HashMap;

#[derive(Debug)]
pub struct Theme {
    name: String,
    roles: HashMap<&'static str, u32>,
}

const LIMIT: usize = 48;

impl Theme {
    /// The role's colour, if the theme gives it.
    pub fn role(&self, key: &str) -> Option<u32> {
        let found = self.roles.get(key).copied();
        println!("{}: {:?} of {LIMIT}", self.name, found);
        found
    }
}
]=])
local diff = write("look.diff", [=[
--- a/look.rs
+++ b/look.rs
@@ -10,3 +10,3 @@
-const LIMIT: usize = 40;
+const LIMIT: usize = 48;
 impl Theme {
]=])
t.open(diff)
t.keys "C-x 2"
t.open(code)
local field = t.lua [[ return ned.buffer.current():text():find("    name", 1, true) - 1 ]]
t.lua(("ned.view.current():set_selections({ %d })"):format(field))
t.keys "C-SPC C-n"
t.settle()

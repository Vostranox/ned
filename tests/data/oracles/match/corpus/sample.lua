-- sample.lua -- language-layer probe for ned
local M = {}

--[[
A long comment
spanning lines.
]]

local config = {
    name = "probe",
    sizes = { 1, 2, 3 },
    nested = {
        deep = true,
    },
}

function M.setup(opts)
    opts = opts or {}
    for k, v in pairs(opts) do
        config[k] = v
    end
    if config.name == "probe" then
        print("probe")
    elseif config.name == nil then
        error("no name")
    else
        print(config.name)
    end
end

local function count(t)
    local n = 0
    for _ in pairs(t) do
        n = n + 1
    end
    while n > 10 do
        n = n - 1
    end
    repeat
        n = n + 1
    until n > 3
    return n
end

M.count = count
M.text = [[long
string with "quotes"]]

return M

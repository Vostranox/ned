local record Point
   x: number
   y: number
end

-- The distance of a point from the origin.
local function norm(p: Point): number
   return math.sqrt(p.x * p.x + p.y * p.y)
end

print(norm({ x = 3, y = 4 }), "five")

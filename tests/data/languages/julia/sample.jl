# sample.jl
module Sample

"Greet someone."
function greet(name::String; loud::Bool=false)
    greeting = "Hello, $name"
    return loud ? uppercase(greeting) : greeting
end

end

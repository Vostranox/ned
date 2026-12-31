# sample.R
greet <- function(name, loud = FALSE) {
  greeting <- paste("Hello,", name)
  if (loud) toupper(greeting) else greeting
}
print(greet("world"))

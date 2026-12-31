; Return the length of the greeting.
@message = constant [6 x i8] c"Hello\00"

define i32 @greet() {
entry:
  ret i32 5
}

(* A greeting suitable for printing. *)
type greeting = Greeting of string

let salutation = "Hello"

let greet first last =
  Greeting (salutation ^ " " ^ first ^ " " ^ last)

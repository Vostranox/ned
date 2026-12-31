-module(sample).
-export([greet/1]).

%% Greet a visitor by name.
greet([]) -> "Hello";
greet(Name) -> "Hello " ++ Name.

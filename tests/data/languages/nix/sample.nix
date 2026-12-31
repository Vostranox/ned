# sample.nix
{ pkgs ? import <nixpkgs> { } }:
let
  name = "world";
in pkgs.mkShell {
  buildInputs = [ pkgs.hello ];
  shellHook = "echo Hello, ${name}";
}

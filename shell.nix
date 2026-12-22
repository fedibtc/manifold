# DevShell entrypoint for manifold (`nix-shell`).
{
  shell ? "default",
  system ? builtins.currentSystem,
}:

(import ./default.nix { inherit system; }).devShells.${shell}

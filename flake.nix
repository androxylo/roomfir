{
  description = "Room-correction FIR generator and passive crossover designer with MCP stdio server";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" "x86_64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f (import nixpkgs { inherit system; }));
    in
    {
      packages = forAllSystems (pkgs:
        let
          cargoToml = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "roomfir";
            version = cargoToml.workspace.package.version;
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            cargoBuildFlags = [ "--bin" "roomfir" ];
            doCheck = false;
            meta = with pkgs.lib; {
              description = "Room-correction FIR generator and passive crossover designer (CLI + MCP server)";
              homepage = "https://github.com/androxylo/roomfir";
              license = licenses.gpl3Plus;
              mainProgram = "roomfir";
            };
          };
        });
      checks = forAllSystems (pkgs: { default = self.packages.${pkgs.system}.default; });
      overlays.default = final: prev: { roomfir = self.packages.${prev.system}.default; };
    };
}

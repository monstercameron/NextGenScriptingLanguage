{
  description = "Execute: readable Unix workflows with declarative applets and direct pipes";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs = { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs:
        let
          execute = pkgs.rustPlatform.buildRustPackage {
            pname = "execute";
            version = "0.9.0-rc.5";

            src = ./.;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = [ pkgs.pkg-config ];

            buildFeatures = [ "full" ];
            cargoBuildFlags = [ "--bins" ];

            # The full integration suite expects host Unix tools and test fixtures.
            # CI validates the test suite separately.
            doCheck = false;

            postInstall = ''
              for helper in execute-model execute-applet; do
                if [ -f "$out/bin/$helper" ]; then
                  (cd "$out/bin" && sha256sum "$helper" > "$helper.sha256")
                fi
              done

              mkdir -p "$out/share/execute"
              cp -r manifests "$out/share/execute/manifests"

              install -Dm644 README.md "$out/share/execute/README.md"
              install -Dm644 LICENSE "$out/share/execute/LICENSE"

              for doc in language.md grammar.md windows.md releases.md; do
                install -Dm644 "docs/$doc" "$out/share/execute/docs/$doc"
              done

              install -Dm644 editors/vscode/syntaxes/execute.tmLanguage.json \
                "$out/share/execute/editors/vscode/syntaxes/execute.tmLanguage.json"
              install -Dm644 editors/vscode/language-configuration.json \
                "$out/share/execute/editors/vscode/language-configuration.json"

              install -Dm644 completions/execute.bash \
                "$out/share/bash-completion/completions/execute"
              install -Dm644 completions/_execute \
                "$out/share/zsh/site-functions/_execute"
              install -Dm644 completions/execute.fish \
                "$out/share/fish/vendor_completions.d/execute.fish"

              install -Dm644 docs/man/execute.1 \
                "$out/share/man/man1/execute.1"
            '';

            meta = {
              description = "Readable Unix workflows with declarative applets and direct pipes";
              homepage = "https://github.com/monstercameron/NextGenScriptingLanguage";
              license = lib.licenses.mit;
              mainProgram = "execute";
              platforms = systems;
            };
          };
        in
        {
          inherit execute;
          default = execute;
        });

      apps = forAllSystems (pkgs:
        let
          execute = self.packages.${pkgs.stdenv.hostPlatform.system}.execute;
          app = {
            type = "app";
            program = lib.getExe execute;
          };
        in
        {
          execute = app;
          default = app;
        });

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            clippy
            rustfmt
            python3
            pkg-config
          ];
        };
      });
    };
}

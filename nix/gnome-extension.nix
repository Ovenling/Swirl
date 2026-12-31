{ lib, stdenvNoCC }:
stdenvNoCC.mkDerivation {
  pname = "gnome-shell-extension-swirl";
  version = (builtins.fromTOML (builtins.readFile ../Cargo.toml)).workspace.package.version;
  src = ../gnome/extension;
  dontBuild = true;
  installPhase = ''
    runHook preInstall
    destination="$out/share/gnome-shell/extensions/ing.ovenl.swirl"
    mkdir -p "$destination"
    cp metadata.json *.js "$destination/"
    install -Dm644 ${../LICENSE} "$out/share/licenses/gnome-shell-extension-swirl/LICENSE"
    runHook postInstall
  '';
  passthru.extensionUuid = "ing.ovenl.swirl";
  meta = {
    description = "Optional native Wayland radial menus for Swirl on GNOME Shell 50";
    platforms = lib.platforms.linux;
    license = lib.licenses.mit;
  };
}

{ pkgs ? import <nixpkgs> { } }:
pkgs.mkShell {
  packages = with pkgs; [
    at-spi2-core
    dbus
    gobject-introspection
    grim
    gtk3
    imagemagick
    openbox
    xorg-server
    (python3.withPackages (python: [ python.pillow python.pygobject3 ]))
  ];
  shellHook = ''
    export ATSPI_BIN=${pkgs.at-spi2-core}/libexec
    export XDG_DATA_DIRS=${pkgs.gtk3}/share/gsettings-schemas/${pkgs.gtk3.name}:$XDG_DATA_DIRS
  '';
}

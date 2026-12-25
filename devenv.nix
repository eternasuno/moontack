{ pkgs, ... }:

{
  languages.rust = {
    enable = true;
    channel = "stable";
    version = "1.101.0";
    mold.enable = pkgs.stdenv.isLinux;
  };
}

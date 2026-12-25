self:
{
  lib,
  pkgs,
  config,
  ...
}:
with lib;
let
  cfg = config.programs.sawari-vis;
  sawari-vis = self.packages.${pkgs.stdenv.hostPlatform.system}.default;

  tomlFormat = pkgs.formats.toml { };
in
{
  options.programs.sawari-vis = {
    enable = mkEnableOption "sawari-vis";
    package = mkOption {
      type = types.package;
      default = sawari-vis;
      description = "The sawari-vis package to use";
    };

    settings = mkOption {
      type = tomlFormat.type;
      default = { };
      example = literalExpression ''
        themes = {
          aurora = {
            stops = [
              "#00ffaa"
              "#0066ff"
              "#ff00aa"
            ];
            mode = "blend";          # vertical | amplitude | blend
            vertical_mix = 0.5;
            amplitude_mix = 0.5;
          };
        };
      '';
      description = "Settings for sawari-vis";
    };
  };
  config = mkIf cfg.enable {
    home.packages = mkIf (cfg.package != null) [ cfg.package ];

    xdg.configFile."sawari/config.toml" = mkIf (cfg.settings != { }) {
      source = tomlFormat.generate "config.toml" cfg.settings;
    };
  };
}

{
  rustToolchain,
  writeShellApplication,
}:
writeShellApplication {
  name = "sawari";
  runtimeInputs = [
    rustToolchain
  ];
  text = ''
    cargo run
  '';
}

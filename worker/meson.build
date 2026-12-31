# This just builds `flatc`, which npm-scripts.mjs runs to generate the
# TypeScript code from the schemas in the fbs folder.
project(
  'mediasoup-flatc',
  ['cpp'],
  default_options : [
    'cpp_std=c++20',
    'warning_level=1',
    'default_library=static',
  ],
  meson_version: '>= 1.1.0',
)

subproject(
  'flatbuffers',
  default_options: [
    'warning_level=0',
  ],
)

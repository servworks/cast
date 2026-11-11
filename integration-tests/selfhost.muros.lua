local muros = require("muros")

muros.cache = { default = "muros-ci" }
muros.recipe { name = "ci", attribute = "ci.x86_64-linux", flake_dir = "source" }

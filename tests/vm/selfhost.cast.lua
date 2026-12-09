local cast = require("cast")

cast.cache = { default = "cast-ci" }
cast.recipe { name = "ci", attribute = "ci.x86_64-linux", flake_dir = "source" }

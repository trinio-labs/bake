# 🍪 bake 🍪

Yet another task runner. This time it's tasty.

Bake is a fast, reliable task runner built in Rust for managing dependent build, test, and deploy tasks in complex projects. It features intelligent caching, parallel execution, and a powerful template system.

## Key Features

- **🔄 Parallel Execution** - Run multiple tasks simultaneously with dependency resolution
- **🧮 CPU-aware** - Recipes declare `cpus`, and every bake process on the machine shares one machine-wide CPU limit (macOS and Linux)
- **💾 Smart Caching** - Local and remote caching (S3, GCS) with content-based invalidation  
- **📝 Template System** - Reusable recipe templates with typed parameters
- **🌳 Visual Planning** - Clean tree-style execution plan visualization
- **⚡ Built in Rust** - Fast, reliable, and memory-safe

## Installation

### Homebrew (macOS/Linux)

```bash
brew install trinio-labs/tap/bake
```

### Cargo

```bash
cargo install bake-cli
```

[More installation options →](docs/getting-started/installation.md)

## Quick Start

Create a `bake.yml` and `cookbook.yml`, then run your tasks:

```bash
# Run all recipes
bake

# Run specific recipe  
bake app:build

# Override variables
bake --var environment=production

# Generate Codex and Claude Bake helper assets for this repo
bake --generate skill
```

[5-minute tutorial →](docs/getting-started/quick-start.md)

## Project Structure

A Bake project organizes tasks into **cookbooks** and **recipes**:

```
my-project/
├── bake.yml              # Project configuration
├── frontend/
│   ├── cookbook.yml      # Cookbook with recipes
│   └── src/
└── backend/
    ├── cookbook.yml
    └── src/
```

- **Projects** contain cookbooks and global settings
- **Cookbooks** group related recipes (typically per package/service)  
- **Recipes** are individual tasks that can run and cache

## Core Concepts

### Variables & Templates

Use variables throughout your configuration:

```yaml
# bake.yml
variables:
  environment: development
  version: "1.0.0"

# cookbook.yml  
recipes:
  build:
    run: |
      echo "Building v{{var.version}} for {{var.environment}}"
      npm run build:{{var.environment}}
```

### Smart Caching

Recipes cache automatically based on input files and dependencies:

```yaml
recipes:
  build:
    cache:
      inputs:
        - "src/**/*"
        - "package.json"
      outputs: 
        - "dist/**/*"
    run: npm run build
```

### Dependencies

Recipes can depend on other recipes:

```yaml
recipes:
  deploy:
    dependencies: [build, test]
    run: ./deploy.sh
```

### CPU Requests

```yaml
recipes:
  test:
    cpus: {min: 2, max: 8}   # starts with 2 to 8 cores, passed to the command as BAKE_CPUS
    run: cargo test --jobs $BAKE_CPUS
```

`maxParallel` (or `-j`) bounds the cores granted at once. Bake processes of one user also share a machine limit (default: cores - 1, at least 1), configurable with `machineLimit` and `overcommitFactor` in `~/.bake/config.yaml`; `BAKE_NO_MACHINE_LIMIT=1` opts a process out. Ctrl-C, SIGTERM and fast-fail stop running commands, and commands read an empty standard input when bake runs at a terminal. See the [configuration guide](docs/guides/configuration.md#cpu-requests-and-the-machine-limit).

## Shell Completions

Bake supports tab completion for bash, zsh, and fish — including cookbook:recipe names and descriptions.

Generate a completion script with:

```bash
bake --completions bash  # or zsh, fish
```

### Bash

```bash
bake --completions bash > ~/.local/share/bash-completion/completions/bake
```

### Zsh

```bash
# Standard zsh (e.g. system zsh on macOS):
bake --completions zsh > ~/.zfunc/_bake

# If zsh was installed via Homebrew, use the Homebrew completions directory instead:
bake --completions zsh > $(brew --prefix)/share/zsh/site-functions/_bake
```

Make sure `~/.zfunc` (or the Homebrew path) is in your `fpath` before `compinit`:

```zsh
# In your ~/.zshrc (for standard zsh):
fpath=(~/.zfunc $fpath)
autoload -Uz compinit && compinit
```

### Fish

```bash
bake --completions fish > ~/.config/fish/completions/bake.fish
```

After installing, restart your shell or source the completion file.

## Documentation

### Getting Started
- [Installation](docs/getting-started/installation.md)
- [Quick Start](docs/getting-started/quick-start.md) 
- [First Project Tutorial](docs/getting-started/first-project.md)

### Guides
- [Configuration](docs/guides/configuration.md)
- [Variables](docs/guides/variables.md)
- [Caching](docs/guides/caching.md)
- [Recipe Templates](docs/guides/recipe-templates.md)
- [Custom Helpers](docs/guides/custom-helpers.md)
- [Best Practices](docs/guides/best-practices.md)
- [Troubleshooting](docs/guides/troubleshooting.md)

### Reference
- [CLI Commands](docs/reference/cli-commands.md)
- [Configuration Schema](docs/reference/configuration-schema.md)

## Community

- [Contributing](docs/development/contributing.md)
- [GitHub Issues](https://github.com/trinio-labs/bake/issues)
- [Changelog](CHANGELOG.md)

## License

[View License](LICENSE)

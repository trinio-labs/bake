# Configuration Guide

Bake uses YAML configuration files to define projects, cookbooks, and recipes. This guide covers the structure and options for each configuration file type.

## Configuration File Types

Bake uses three types of configuration files:

- **`bake.yml`** - Project-level configuration in the project root
- **`cookbook.yml`** - Cookbook configuration in each cookbook directory
- **`.bake/templates/*.yml`** - Recipe templates for reusable patterns
- **`.bake/helpers/*.yml`** - Custom Handlebars helpers for template functionality

## Project Configuration (`bake.yml`)

The root `bake.yml` file defines project-wide settings and variables for your project. Cookbooks are automatically discovered by finding `cookbook.yml` files throughout your directory tree.

### Basic Structure

```yaml
# bake.yml
name: "My Application"
description: "Example Bake project"

# Define project-wide variables
variables:
  environment: development
  version: "1.0.0"
  node_version: "18"

# Environment-specific overrides
overrides:
  production:
    environment: production
    version: "2.0.0"
  staging:
    environment: staging

# Global configuration
config:
  maxParallel: 4
  fastFail: true
  verbose: false
  cleanEnvironment: false
  minVersion: "0.11.0"
  
  # Cache configuration
  cache:
    local:
      enabled: true
      path: .bake/cache
      
  # Update configuration  
  update:
    enabled: true
    check_interval_days: 7
    auto_update: false
```

### Configuration Options

#### Project Metadata

- **`name`** (optional) - Human-readable project name
- **`description`** (optional) - Project description

#### Cookbook Discovery

Cookbooks are automatically discovered by recursively scanning your project directory for files named `cookbook.yml` or `cookbook.yaml`. No manual configuration is required.

```bash
# Example project structure - cookbooks are discovered automatically:
my-project/
├── bake.yml                    # Project configuration
├── frontend/
│   ├── cookbook.yml           # Frontend cookbook (auto-discovered)
│   └── src/
├── backend/
│   ├── cookbook.yml           # Backend cookbook (auto-discovered)
│   └── src/
├── services/
│   └── auth/
│       └── cookbook.yml       # Auth service cookbook (auto-discovered)
└── libs/
    ├── shared/
    │   └── cookbook.yml       # Shared library cookbook (auto-discovered)
    └── utils/
        └── cookbook.yml       # Utils cookbook (auto-discovered)
```

#### Tool Configuration

- **`maxParallel`** - Maximum cores granted to running recipe commands at once, so a recipe that declares no `cpus` counts as one (default: CPU cores - 1, never below 1). `-j`/`--jobs` overrides it. See [CPU requests and the machine limit](#cpu-requests-and-the-machine-limit)
- **`fastFail`** - Stop all execution on first failure, including the commands already running (default: `false`; `-f` turns it on)
- **`verbose`** - Enable detailed output (default: `false`)
- **`cleanEnvironment`** - Run recipes with clean environment variables (default: `false`)
- **`minVersion`** - Minimum Bake version required (default: none)

```yaml
config:
  maxParallel: 8           # Run up to 8 recipes in parallel
  fastFail: false          # Continue execution despite failures
  verbose: true            # Show detailed output
  cleanEnvironment: true   # Clean env vars for all recipes
  minVersion: "0.11.0"     # Require Bake v0.11.0 or later
```

#### Variable System

Define project-wide variables available to all cookbooks and recipes.

**See the [Variables Guide](variables.md) for complete documentation.**

#### Environment Overrides

Define environment-specific variable overrides that apply based on the environment context. This is useful for managing different configurations across development, staging, and production environments.

```yaml
variables:
  api_url: "http://localhost:3000"
  debug: true
  max_connections: 10

overrides:
  staging:
    api_url: "https://staging-api.example.com"
    debug: false
  production:
    api_url: "https://api.example.com"
    debug: false
    max_connections: 100
```

Environment overrides can be specified at three levels:
- **Project level** - Applies to all cookbooks and recipes
- **Cookbook level** - Applies to all recipes in the cookbook
- **Recipe level** - Applies only to that specific recipe

To activate an environment, use the `--env` flag:

```bash
bake --env production build
```

#### Cache Configuration

Configure local and remote caching for better performance.

**See the [Caching Guide](caching.md) for complete documentation.**

#### Update Configuration

Control Bake's auto-update behavior.

**See the [Auto-Update Reference](../reference/auto-update.md) for complete documentation.**

## Cookbook Configuration (`cookbook.yml`)

Each cookbook directory contains a `cookbook.yml` file that defines the cookbook's recipes and configuration.

### Basic Structure

```yaml  
# cookbook.yml
name: frontend
description: "React frontend application"

# Cookbook-level variables
variables:
  app_name: "frontend-app"
  build_env: "{{var.environment}}"
  output_dir: "dist-{{var.build_env}}"

# Environment-specific overrides
overrides:
  production:
    build_env: "production"
    output_dir: "dist-prod"

# Cookbook tags for filtering
tags:
  - frontend
  - web

# Environment variables to expose to recipes
environment:
  - NODE_ENV
  - API_URL
  - BUILD_ID

# Recipe definitions
recipes:
  install:
    description: "Install dependencies"
    cache:
      inputs:
        - "package.json"
        - "package-lock.json"  
    run: npm ci

  build:
    description: "Build the application"
    cache:
      inputs:
        - "src/**/*"
        - "package.json"
        - "tsconfig.json"
      outputs:
        - "{{var.output_dir}}/**/*"
    dependencies:
      - install
      - shared:build
    environment:
      - NODE_ENV
    variables:
      NODE_ENV: "{{var.build_env}}"
    run: |
      echo "Building {{var.app_name}} for {{var.build_env}}"
      npm run build
```

### Cookbook Properties

#### Metadata

- **`name`** (required) - Cookbook identifier used in dependencies (`cookbook:recipe`)
- **`description`** (optional) - Human-readable description

#### Tags

Tags enable filtering and organization of recipes:

- **`tags`** (optional) - Array of strings for categorizing the cookbook (e.g., "frontend", "backend", "api")
- Recipes without their own tags inherit these cookbook tags
- Use tags with `--tags` flag to filter recipe execution

```yaml
tags:
  - frontend
  - web
  - react

recipes:
  build:
    # Inherits cookbook tags: frontend, web, react
    run: npm run build

  deploy:
    # Has its own tags, overrides cookbook tags
    tags: [deployment, production]
    run: ./deploy.sh
```

#### Variables

Cookbook-level variables inherit from project variables and can be overridden at the recipe level.

```yaml
variables:
  # Reference project variables
  environment: "{{var.environment}}"
  
  # Define new variables  
  service_name: "my-service"
  port: 3000
  
  # Computed variables
  service_url: "http://localhost:{{var.port}}"
```

#### Environment Variables

List environment variables that recipes in this cookbook may access:

```yaml
environment:
  - NODE_ENV          # Available to all recipes
  - DATABASE_URL      
  - API_KEY
```

#### Recipes

Define the tasks that can be executed in this cookbook.

## Recipe Configuration

Recipes are individual tasks defined within cookbooks. Each recipe specifies its inputs, outputs, dependencies, and execution command.

### Basic Recipe Structure

```yaml
recipes:
  recipe-name:
    description: "Human-readable description"  # Optional but recommended
    tags:              # Tags for filtering (optional)
      - build
      - frontend
    inputs:             # Files that affect this recipe
      - "src/**/*.ts"
      - "package.json"
    outputs:           # Files produced by this recipe
      - "dist/**/*"
    dependencies:      # Other recipes that must run first
      - install
      - shared:build
    environment:       # Environment variables for this recipe
      - NODE_ENV
      - BUILD_TARGET
    variables:         # Recipe-specific variables
      BUILD_TARGET: development
      OPTIMIZE: false
    overrides:         # Environment-specific overrides
      production:
        BUILD_TARGET: production
        OPTIMIZE: true
    run: |             # Command to execute (required)
      echo "Building for {{var.BUILD_TARGET}}..."
      npm run build
```

### Recipe Properties

#### Required Properties

- **`run`** - Shell command to execute (string or multi-line string)

#### Optional Properties

- **`description`** - Human-readable description
- **`tags`** - Array of strings for categorizing this recipe (overrides cookbook tags if specified)
- **`inputs`** - Glob patterns for input files (affects caching)
- **`outputs`** - Glob patterns for output files (affects caching)
- **`dependencies`** - List of recipes that must run first
- **`environment`** - Environment variables to include
- **`cpus`** - CPU request: an integer, or `{min, max}` for a floor and ceiling (default `1`). The command receives its CPU grant in `BAKE_CPUS`, which never affects the cache key
- **`variables`** - Recipe-specific variable definitions
- **`overrides`** - Environment-specific variable overrides for this recipe
- **`template`** - Use a recipe template instead of `run` command

### CPU requests and the machine limit

A recipe declares how many cores it can use with `cpus`:

```yaml
recipes:
  compile:
    cpus: 4                  # 4 cores, lowered only to fit a smaller limit
    run: cargo build
  test:
    cpus: {min: 2, max: 8}   # starts with at least 2, uses up to 8
    run: cargo test
```

An integer is both the floor (the fewest cores the recipe will start with) and the ceiling (the most it can use). With `{min, max}` they are separate, and a missing `max` defaults to the capacity of the bake process, which is the effective `maxParallel` or a lower `BAKE_CPUS` that bake inherited. A floor above that capacity, or above the machine limit described below, is lowered to fit, and with `verbose` on bake prints each one it lowered. The command starts with a CPU grant, the number of cores bake decided it may use, and finds it in the `BAKE_CPUS` environment variable, so `cargo test --jobs $BAKE_CPUS` or `make -j$BAKE_CPUS` just works. `BAKE_CPUS` is left out of cache keys, so a different grant does not invalidate a cached result.

`maxParallel` (or `-j`) bounds the total cores granted to running commands, not the number of commands. For recipes without `cpus` each command gets one core, so nothing changes for them. The effective value is at least 1.

A bake started by a recipe command inherits `BAKE_CPUS`, keeps its own grants within that value and takes no machine slots, since the parent already holds them. It refuses to run when `BAKE_CPUS` is not a positive whole number.

#### Machine limit

Bake processes of one user on one machine share a machine limit, the most cores granted at once to recipe commands across all of them. Several bakes started together (in different worktrees, say) therefore no longer each claim every core. Each core of the limit is a machine slot, held while a command runs. A recipe whose floor does not fit the free machine slots waits, and waiters start in the order they began waiting.

Configure it in `~/.bake/config.yaml`:

```yaml
machineLimit: 6          # a whole number of at least 1, or off
overcommitFactor: 1.5    # a finite number of at least 1.0
```

- **`machineLimit`** - Defaults to the machine's cores minus one, at least 1. `off` removes the limit.
- **`overcommitFactor`** - Defaults to 1.5. See idle admission below. `1.0` turns idle admission off.

Unknown keys and bad values are refused with the file and line. Setting `BAKE_NO_MACHINE_LIMIT` to any non-empty value opts a single process out of the limit, so it is bounded only by its own `maxParallel`.

Idle admission lets the oldest waiter start beyond the machine limit when the machine has spare capacity, without changing the order in which waiters start. When the oldest waiter does not fit the free machine slots, bake compares the operating system's CPU counters over a 10-second idle window, and if the idle cores it finds (rounded down) cover the recipe's floor, the recipe starts beyond the machine limit. Its grant is the smallest of its ceiling, the process capacity, the idle cores, and the room left under the machine limit multiplied by the overcommit factor. After one such start, no other happens until a measurement taken entirely after it shows idle cores again.

The shared state lives in `~/.bake/machine.db`, with one lock file per process under `~/.bake/machine/`. When that state cannot be used, bake warns once and runs without the machine limit instead of failing. The machine limit is supported on macOS and Linux.

While recipes wait, a terminal shows `(waiting for machine slots)` on their spinners. When output is not a terminal, or `verbose` is on, bake prints one line the first time a recipe waits. A run in which something waited ends with a line such as `Waited 12.0s for machine slots`, and a cancelled run prints neither summary nor wait line.

After a run that is not cancelled, bake prints a "CPU grants" table of every recipe granted more than one core, with its grant and the average cores it actually used (`unknown` when the operating system does not report CPU time). A run with no such recipe prints no table. Use it to see whether a declared `cpus` is worth it.

#### Cancelling and standard input

Ctrl-C, SIGTERM to bake, and a failure with `fastFail` on all stop every running command together with the processes left in its process group: SIGTERM first, then SIGKILL after 5 seconds. Recipes that have not started never start. A daemon that moves itself out of the process group is not stopped.

A recipe command reads an empty standard input (`/dev/null`) when bake's own standard input is a terminal, so a command cannot hang on a terminal read. When input is piped into bake, the commands inherit it.

### Dependencies

Recipes can depend on other recipes within the same cookbook or in other cookbooks:

```yaml
dependencies:
  # Same cookbook
  - install
  - test
  
  # Other cookbooks  
  - shared:build
  - backend:migrate
  
  # Multiple dependencies
  - [install, shared:build]  # Alternative syntax
```

### Input and Output Patterns

Use glob patterns to specify files that affect recipe execution and caching:

```yaml
cache:
  inputs:
    # Include specific file types
    - "src/**/*.{ts,tsx,js,jsx}"
    - "test/**/*.{ts,js}"
    
    # Include configuration files
    - "package.json" 
    - "tsconfig.json"
    - ".env"
    
    # Include files from other directories
    - "../shared/dist/**/*"              # Relative path
    - "{{project.root}}/config/**/*"     # Absolute path
    
  outputs:  
    # Generated files
    - "dist/**/*"
    - "build/**/*"
    
    # Specific files
    - "bundle-stats.json"
    - "coverage/lcov.info"
    
    # Variable-based paths
    - "{{var.output_dir}}/**/*"
```

### Environment Variables

Specify environment variables that affect recipe output:

```yaml
recipes:
  build:
    environment:
      - NODE_ENV        # Different build for dev/prod
      - API_URL         # Affects build configuration
      - FEATURE_FLAGS   # Conditional compilation
      
    run: |
      echo "NODE_ENV: $NODE_ENV"
      echo "API_URL: $API_URL" 
      npm run build
```

### Recipe Templates

Use templates instead of defining recipes from scratch:

```yaml
recipes:
  build:
    # Use a template instead of 'run' command
    template: node-build-template
    params:
      service_name: "frontend-app"
      build_command: "npm run build:prod"
      port: 3000
```

**See the [Recipe Templates Guide](recipe-templates.md) for complete documentation.**

## Custom Helpers

Extend template functionality with custom Handlebars helpers that can execute shell commands, transform strings, and process data.

### Helper Definition

Create helpers in the `.bake/helpers/` directory:

```yaml
# .bake/helpers/uppercase.yml
name: uppercase
description: Convert text to uppercase
returns: string
parameters:
  text:
    type: string
    required: true
    description: The text to convert
run: |
  echo "{{params.text}}" | tr '[:lower:]' '[:upper:]'
```

### Using Helpers in Recipes

```yaml
recipes:
  build:
    run: |
      # Built-in shell helper
      echo "Git branch: {{shell 'git rev-parse --abbrev-ref HEAD'}}"

      # Custom helper
      echo "{{uppercase text="hello world"}}"  # Outputs: HELLO WORLD

      # Helper with arrays
      {{#each (shell_lines 'ls *.txt')}}
      process-file {{this}}
      {{/each}}
```

### Helper Features

- **Typed Parameters** - string, number, boolean, array, object
- **Default Values** - Optional parameters with defaults
- **Variables** - Helper-specific variables and environment access
- **Return Types** - String or array output
- **Caching** - Results cached based on rendered script

**See the [Custom Helpers Guide](custom-helpers.md) for complete documentation.**

## Configuration Examples

### Simple Project

```yaml
# bake.yml
name: "Simple App"

config:
  maxParallel: 2
```

```yaml
# app/cookbook.yml  
name: app
recipes:
  build:
    cache:
      inputs: ["src/**/*"]
      outputs: ["dist/**/*"] 
    run: |
      mkdir -p dist
      cp src/* dist/
```

### Multi-Service Project

```yaml
# bake.yml
name: "E-commerce Platform"

variables:
  environment: development
  version: "2.1.0"
  api_base: "https://api-{{var.environment}}.shop.com"

config:
  maxParallel: 6
  fastFail: true
  cache:
    local:
      enabled: true
    remotes:
      s3:
        bucket: team-build-cache
        prefix: "shop/{{var.environment}}"
    order: ["local", "s3"]
```

### Complex Recipe Dependencies

```yaml
# deployment/cookbook.yml
name: deployment

recipes:
  test-all:
    dependencies:
      - frontend:test
      - api:test  
      - workers:test
    run: echo "All tests passed"
    
  build-images:
    dependencies:
      - frontend:build
      - api:build
      - workers:build
    run: |
      docker build -t shop/frontend:{{var.version}} frontend/
      docker build -t shop/api:{{var.version}} api/
      docker build -t shop/workers:{{var.version}} workers/
      
  deploy-staging:
    dependencies:
      - test-all
      - build-images
    variables:
      target: staging
    run: |
      kubectl apply -f k8s/staging/
      ./scripts/deploy.sh {{var.target}}
```

## Configuration Validation

### Built-in Validation

Bake validates configuration files automatically:

```bash
# Validate all configuration
bake --validate

# Validate specific cookbook
bake frontend: --validate

# Check for common issues
bake --lint-config
```

### JSON Schema Support

Use JSON Schema for IDE validation and autocompletion:

**See the [Schema Documentation](../development/schemas.md) for setup instructions.**

## Best Practices

### 1. Use Clear Naming

```yaml
# Good
cookbooks:
  - user-service
  - payment-api
  - admin-dashboard

recipes:
  build-production:
    description: "Build optimized production bundle"
    
# Avoid  
cookbooks:
  - svc1
  - api
  - dash
```

### 2. Define Meaningful Dependencies

```yaml
# Express logical dependencies
recipes:
  deploy:
    dependencies: [build, test, security-scan]
    
  integration-test:
    dependencies: [deploy]
```

### 3. Use Specific Input Patterns

```yaml  
# Too broad
cache:
  inputs: ["**/*"]

# Better
cache:
  inputs: ["src/**/*.ts", "package.json", "tsconfig.json"]

# Best  
cache:
  inputs: 
    - "src/**/*.{ts,tsx}"      # Source files
    - "!src/**/*.{test,spec}.ts"  # Exclude tests
    - "package.json"           # Dependencies
    - "tsconfig.json"          # Build config
```

### 4. Document Complex Recipes

```yaml
recipes:
  deploy-production:
    description: |
      Deploy to production environment with:
      - Blue/green deployment strategy
      - Database migrations
      - Cache warmup
      - Smoke tests
    dependencies: [build, test, security-audit]
    run: |
      ./scripts/deploy-production.sh
```

### 5. Use Variables for Flexibility

```yaml
variables:
  # Configurable values
  node_version: "18"
  build_mode: "production"
  target_env: "{{var.environment}}"

recipes:
  setup:
    run: |
      nvm use {{var.node_version}}
      npm run build:{{var.build_mode}}
```

## Troubleshooting

### Common Issues

**Cookbook not found**:
- Verify cookbook directory exists and contains `cookbook.yml`
- Check that the `cookbook.yml` file is valid YAML
- Ensure the cookbook directory is within your project tree

**Recipe dependency errors**:  
- Use `cookbook:recipe` format for cross-cookbook dependencies
- Check recipe names are spelled correctly
- Verify dependent cookbooks exist

**Variable resolution errors**:
- Check variable names and scoping  
- Use `bake --render` to debug variable resolution
- Verify template syntax is correct

**Cache not working**:
- Ensure input/output patterns are correct
- Check file paths are relative to cookbook root
- Verify cache configuration is valid

## Related Documentation

- [Variables Guide](variables.md) - Complete variable system documentation
- [Caching Guide](caching.md) - Cache configuration and optimization
- [Recipe Templates](recipe-templates.md) - Reusable recipe patterns
- [Custom Helpers](custom-helpers.md) - Custom Handlebars helpers for templates
- [CLI Commands](../reference/cli-commands.md) - Command-line options
- [Configuration Schema](../reference/configuration-schema.md) - Complete schema reference
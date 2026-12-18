#!/usr/bin/env bash

# Helm repositories (e.g.: an umbrella chart): the version of the repository is the version of the Helm Chart.
# The appVersion of the chart is left alone, it is updated manually.

# relative_path prints the given path relative to the repository root (. for the root itself)
function relative_path() { # {{{2
  local path=$1

  [[ $path == "$ROOT_DIR" ]] && { printf "."; return 0; }
  printf "%s" "${path#$ROOT_DIR/}"
} # 2}}}

# find_chart_dir prints the folder of the Helm Chart (gitflow.path.chart, relative to the repository root)
function find_chart_dir() { # {{{2
  local folder=$(get_config gitflow.path.chart "$ROOT_DIR/chart")

  is_absolute_path "$folder" || folder="$ROOT_DIR/$folder"
  printf "%s" "${folder%/}"
} # 2}}}

function find_version_file() { # {{{2
  local file=$(get_config gitflow.path.versionfile "")

  if [[ -z $file ]]; then
    file="$(find_chart_dir)/Chart.yaml"
    # Use the shallowest Chart.yaml otherwise (e.g.: Chart.yaml, charts/myapp/Chart.yaml)
    [[ -f $file ]] || file=$(list_repository_files Chart.yaml '*/Chart.yaml' | head -n 1)
  fi
  [[ -n $file ]] && ! is_absolute_path "$file" && file="$ROOT_DIR/$file"

  [[ -f $file ]] || return $(error "Failed to find a Helm Chart (Chart.yaml) in $ROOT_DIR")

  printf "%s" "$file"
  return 0
} # 2}}}

function get_version() { # {{{2
  local file=$1
  local version

  version=$(get_chart_version "$file")
  local status=$? ; (( status )) && return $status
  [[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || return $(error "Failed to get the version from $file")
  printf "%s" $version
  return 0
} # 2}}}

function update_and_stage_version_file() { # {{{2
  local file=$1
  local version=$2
  local status

  update_chart_version "$file" $version
  status=$? ; (( status )) && return $status
  git add "$file"
  status=$? ; (( status )) && { (exit $status); return $(error "Failed to stage ${file##*/}"); }
  return 0
} # 2}}}

# start_instructions displays what to do next after starting a release or a hotfix
#
# Usage: start_instructions <release|hotfix> <branch>
function start_instructions() { # {{{2
  local kind=$1
  local chart_dir=$(dirname "$(find_version_file 2>/dev/null)")
  local relative_dir=$(relative_path "$chart_dir")
  local command="helm dependency update $relative_dir"

  [[ -f $chart_dir/Chart.yaml ]] || return 0
  grep -q '^dependencies:' "$chart_dir/Chart.yaml" || return 0
  # Prefer the Makefile recipe, if any
  [[ -f $ROOT_DIR/Makefile ]] && grep -qE '^dep[ ]*:' "$ROOT_DIR/Makefile" && command="make dep"

  echo ""
  echo "Before finishing the $kind, update the Helm dependencies of the chart:"
  echo ""
  echo "  $command"
  echo "  git add $relative_dir/Chart.lock && git commit -m \"Updated Chart dependencies\""
  echo ""
  echo "If the application version changed, also update the appVersion in $relative_dir/Chart.yaml manually."
  echo ""
} # 2}}}

# lint_staged_files runs helm lint on the chart when some of its files are staged
function lint_staged_files() { # {{{2
  local chart_dir=$(dirname "$(find_version_file 2>/dev/null)")
  local relative_dir=$(relative_path "$chart_dir")
  local status

  [[ -f $chart_dir/Chart.yaml ]] || return 0
  [[ -n $(git diff --cached --name-only --diff-filter=ACMR -- "$relative_dir") ]] || return 0

  if command -v helm &>/dev/null; then
    verbose "Running helm lint on $relative_dir"
    helm lint "$chart_dir" >&2
    status=$? ; (( status )) && { (exit $status); return $(error "helm lint found issues"); }
    (( VERBOSE )) && success "helm lint found no issues"
  else
    warn "helm not found, skipping"
  fi
  return 0
} # 2}}}

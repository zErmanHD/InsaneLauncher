#!/usr/bin/env bash
set -euo pipefail
# shellcheck source=linux/common.sh
source "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"

mode=play
prepare_mode=
print_env=0
game=
game_dir=
while (($#)); do
    case $1 in
        --dry-run|--config|--prepare|--prepare-shaders|--translate)
            [[ $mode == play ]] || die 'Choose only one of --dry-run, --config or --prepare.'
            mode=${1#--}
            if [[ $mode == prepare ]]; then
                shift
                case ${1:-} in
                    full|balanced|fast) prepare_mode=$1 ;;
                    *) die '--prepare requires full, balanced or fast.' ;;
                esac
            fi ;;
        --print-env) print_env=1 ;;
        -h|--help)
            echo 'Usage: bash linux/run.sh [--print-env] [--dry-run] GAME_EXE_OR_DIR [-- vodka run options...]'
            echo '       bash linux/run.sh [--print-env] --prepare full|balanced|fast GAME_EXE_OR_DIR'
            echo '       bash linux/run.sh [--print-env] --config'
            echo '       bash linux/run.sh [--print-env] --prepare-shaders|--translate GAME_DIR [-- options...]'
            echo 'Preparation scans the game directory without starting gameplay.'
            echo 'Only --print-env skips Wine/Proton. --dry-run loads the title and stops after import binding.'
            exit 0 ;;
        --)
            [[ $mode != prepare ]] || die '--prepare takes no additional arguments.'
            shift; break ;;
        -*) die "Unknown option $1. Put vodka run options after --." ;;
        *) [[ -z $game ]] || die 'Pass one game path.'; game=$1 ;;
    esac
    shift
done

if [[ $mode == config ]]; then
    [[ -z $game && $# == 0 ]] || die '--config takes no game path or additional arguments.'
    args=(config)
else
    game=${game:-${LARP_GAME_EXE:-}}
    [[ -n $game ]] || die 'Pass the game executable or folder, or set LARP_GAME_EXE.'
    [[ $game != *$'\r'* && $game != *$'\n'* ]] || die 'Invalid game path.'
    if [[ $mode == prepare-shaders || $mode == translate ]]; then
        [[ $game == /* ]] || die 'Use an absolute Linux path for the game.'
    fi
    if [[ -d $game ]]; then
        [[ -f $game/game_scarlett_master.exe ]] || game=$game/game
        game=$game/game_scarlett_master.exe
    fi
    [[ -f $game && -r $game ]] || die "Game executable missing or unreadable: $game"
    [[ ${game,,} == *.exe ]] || die 'Choose the game executable (.exe) or its folder.'
    game=$(linux_path "$game")
    game_dir=$(dirname -- "$game")
    export LARP_GAME_DIR
    LARP_GAME_DIR=$(wine_path "$game_dir")
    if [[ $mode == prepare-shaders || $mode == translate ]]; then
        args=("$mode" "$LARP_GAME_DIR" "$@")
    elif [[ $mode == prepare ]]; then
        # Scan the same directory the Windows launcher uses, including archives
        # alongside the executable, even when passed a parent or the file itself.
        args=(prepare-shaders "$(wine_path "$game_dir")" --prepare-mode "$prepare_mode")
    else
        # Only the wrapper controls execution. The second separator belongs to
        # clap and everything beyond it is a literal argument for the title.
        for arg in "$@"; do
            [[ $arg != -- ]] || break
            [[ $arg != --execute && $arg != --execute=* ]] || die 'Do not forward --execute. Omit --dry-run to play.'
        done
        args=(run "$(wine_path "$game")")
        if [[ $mode == play ]]; then args+=(--execute); fi
        args+=("$@")
    fi
fi

preflight
export LARP_DATA_DIR LARP_CACHE_DIR LARP_SHADER_REPLACE
LARP_DATA_DIR=$(wine_path "$data")
LARP_CACHE_DIR=$(wine_path "$cache")
LARP_SHADER_REPLACE=$(wine_path "$shaders")
# Some Proton builds lose the Windows process's stderr. An explicitly
# empty override disables the extra log, including under Proton.
if [[ $runner == proton ]]; then
    export LARP_LOG_FILE=${LARP_LOG_FILE-"$cache/last-run.log"}
fi
# Check before linux_path resolves links. A redirected log must not
# truncate an unrelated file or block launch on a pipe.
if [[ ${LARP_LOG_FILE:-} == /* && ( -L $LARP_LOG_FILE || ( -e $LARP_LOG_FILE && ! -f $LARP_LOG_FILE ) ) ]]; then
    printf 'Skipping non-regular VODKA log: %s\n' "$LARP_LOG_FILE" >&2
    export LARP_LOG_FILE=
fi
if ((!print_env)) && [[ -n ${LARP_LOG_FILE:-} ]]; then
    printf 'VODKA log: %s\n' "$LARP_LOG_FILE" >&2
fi
# Detect the primary discrete GPU vendor so AMD RADV and NVIDIA Vulkan/NVAPI
# optimizations never leak onto the other vendor (including hybrid Ryzen + RTX rigs).
gpu_vendor=${LARP_LINUX_GPU_VENDOR:-}
if [[ -z $gpu_vendor ]]; then
    has_nvidia=0
    has_amd=0
    for vf in /sys/class/drm/card*/device/vendor; do
        [[ -r $vf ]] || continue
        case $(<"$vf") in
            0x10de|0x10DE) has_nvidia=1 ;;
            0x1002) has_amd=1 ;;
        esac
    done
    if ((has_nvidia)); then
        gpu_vendor=nvidia
    elif ((has_amd)); then
        gpu_vendor=amd
    else
        gpu_vendor=other
    fi
fi
# Match the desktop launcher's upscaler/runtime search order for direct and legacy launches.
# An explicit override (including an empty value) always wins.
if [[ ! -v LARP_DLSS_PATH ]]; then
    if [[ -f $bin/dlss/nvngx_dlss.dll ]]; then
        export LARP_DLSS_PATH="$bin/dlss"
    elif [[ -n $game_dir && -f $game_dir/bin/dlss/nvngx_dlss.dll ]]; then
        export LARP_DLSS_PATH="$game_dir/bin/dlss"
    fi
fi
if [[ ! -v LARP_STREAMLINE_DIR ]]; then
    if [[ -f $bin/streamline/sl.interposer.dll ]]; then
        export LARP_STREAMLINE_DIR="$bin/streamline"
    elif [[ -n $game_dir && -f $game_dir/bin/streamline/sl.interposer.dll ]]; then
        export LARP_STREAMLINE_DIR="$game_dir/bin/streamline"
    fi
fi
if [[ ! -v LARP_DLSS_INT8_DIR ]]; then
    if [[ -f $bin/dlss-int8/dlssg_sm86.dll ]]; then
        export LARP_DLSS_INT8_DIR="$bin/dlss-int8"
    elif [[ -n $game_dir && -f $game_dir/bin/dlss-int8/dlssg_sm86.dll ]]; then
        export LARP_DLSS_INT8_DIR="$game_dir/bin/dlss-int8"
    fi
fi
if [[ ! -v LARP_FSR_PATH ]]; then
    fsr_loader=amd_fidelityfx_loader_dx12.dll
    if [[ -f $bin/fsr/$fsr_loader ]]; then
        export LARP_FSR_PATH="$bin/fsr"
    elif [[ -n $game_dir && -f $game_dir/bin/fsr/$fsr_loader ]]; then
        export LARP_FSR_PATH="$game_dir/bin/fsr"
    fi
fi
if [[ ! -v LARP_XESS_PATH ]]; then
    xess_dll=libxess.dll
    if [[ -f $bin/xess/$xess_dll ]]; then
        export LARP_XESS_PATH="$bin/xess"
    elif [[ -n $game_dir && -f $game_dir/bin/xess/$xess_dll ]]; then
        export LARP_XESS_PATH="$game_dir/bin/xess"
    fi
fi
if [[ $gpu_vendor == amd && ! -v LARP_NR_PATH ]]; then
    nr_dll=vodka_nr.dll
    if [[ -f $bin/nr/$nr_dll ]]; then
        export LARP_NR_PATH="$bin/nr"
    elif [[ -n $game_dir && -f $game_dir/bin/nr/$nr_dll ]]; then
        export LARP_NR_PATH="$game_dir/bin/nr"
    fi
fi
# Explicit optional runtime folders, bindings and logs use Windows paths
# inside the CLI. Keep already translated Windows overrides intact.
extra_paths=()
if [[ $gpu_vendor == amd && ${DLSSNR_INT4:-1} != 0 && -f $bin/nr/layer/libVkLayer_dlssnr_int4.so ]]; then
    extra_paths+=("$bin/nr/layer")
    if [[ :${VK_INSTANCE_LAYERS:-}: != *:VK_LAYER_DLSSNR_int4:* ]]; then
        export VK_INSTANCE_LAYERS="${VK_INSTANCE_LAYERS:+$VK_INSTANCE_LAYERS:}VK_LAYER_DLSSNR_int4"
    fi
fi
for key in LARP_FSR_PATH LARP_DLSS_PATH LARP_DLSS_INT8_DIR LARP_STREAMLINE_DIR LARP_XESS_PATH LARP_NR_PATH LARP_SDL_PATH LARP_MODS_DIR LARP_MNK_BINDINGS LARP_MFG_UNLOCKER LARP_LOG_FILE; do
    value=${!key:-}
    [[ -n $value ]] || continue
    [[ $value != *$'\n'* && $value != *$'\r'* ]] || die "Invalid path for $key"
    case $value in
        [a-zA-Z]:[\\/]*|\\\\*) continue ;;
        /*) ;;
        *) die "Use an absolute Linux or Windows path for $key." ;;
    esac
    path=$(linux_path "$value")
    if [[ $key == LARP_MNK_BINDINGS || $key == LARP_MFG_UNLOCKER || $key == LARP_LOG_FILE ]]; then
        extra_paths+=("$(dirname -- "$path")")
    else
        extra_paths+=("$path")
    fi
    mapped=$(wine_path "$path")
    export "$key=$mapped"
done
export VKD3D_CONFIG=${VKD3D_CONFIG-pipeline_library_app_cache}
if [[ $gpu_vendor == nvidia ]]; then
    export PROTON_ENABLE_NVAPI=${PROTON_ENABLE_NVAPI:-1}
    export PROTON_HIDE_NVIDIA_GPU=${PROTON_HIDE_NVIDIA_GPU:-0}
    export DXVK_ENABLE_NVAPI=${DXVK_ENABLE_NVAPI:-1}
    export __GL_SHADER_DISK_CACHE=${__GL_SHADER_DISK_CACHE:-1}
    export __GL_SHADER_DISK_CACHE_SKIP_CLEANUP=${__GL_SHADER_DISK_CACHE_SKIP_CLEANUP:-1}
    export __GL_SHADER_DISK_CACHE_SIZE=${__GL_SHADER_DISK_CACHE_SIZE:-10737418240}
elif [[ $gpu_vendor == amd ]]; then
    export MESA_SHADER_CACHE_MAX_SIZE=${MESA_SHADER_CACHE_MAX_SIZE:-32G}
    export radv_gfx12_hiz_wa=${radv_gfx12_hiz_wa:-partial}
    export radv_prefer_2d_swizzle_for_3d_storage=${radv_prefer_2d_swizzle_for_3d_storage:-true}
    export LARP_AMD_GLASS_PREPASS=${LARP_AMD_GLASS_PREPASS:-1}
fi
export LARP_OPT_RELEASE_HELD=${LARP_OPT_RELEASE_HELD:-1}
export LARP_OPT_VIEW_MIRROR=${LARP_OPT_VIEW_MIRROR:-1}
export LARP_RT_SCOPED_BARRIERS=${LARP_RT_SCOPED_BARRIERS:-1}
export LARP_RT_PREBUILD_MEMO=${LARP_RT_PREBUILD_MEMO:-1}
export LARP_ADAPTIVE_MIP_LIMITS=${LARP_ADAPTIVE_MIP_LIMITS:-1}
export LARP_RECORD_PRIORITY=${LARP_RECORD_PRIORITY:-1}
export LARP_CBV_SCRATCH_REUSE=${LARP_CBV_SCRATCH_REUSE:-1}
export LARP_ASYNC_CLOSE=${LARP_ASYNC_CLOSE:-1}
export LARP_COPY_SLAB_BINS=${LARP_COPY_SLAB_BINS:-1}
export LARP_PSO_PREBIND=${LARP_PSO_PREBIND:-1}
export LARP_WEATHER_FIX=${LARP_WEATHER_FIX:-1}
export LARP_WATER_TAPS=${LARP_WATER_TAPS:-1}
export LARP_SPOTIFY_RADIO=${LARP_SPOTIFY_RADIO:-1}
sr_pid=
sr_shm=
sr_bin=
if [[ $mode == play && ${LARP_SPOTIFY_RADIO} == 1 ]]; then
    if [[ -x $bin/linux/insane-spotify-radio ]]; then
        sr_bin=$bin/linux/insane-spotify-radio
        sr_logo=$bin/linux/spotify.png
    elif [[ -x $bin/linux/spotify-radio/insane-spotify-radio ]]; then
        sr_bin=$bin/linux/spotify-radio/insane-spotify-radio
        sr_logo=$bin/linux/spotify-radio/spotify.png
    fi
fi
if [[ $runner == proton ]]; then
    # MFG-Unlocker under Proton needs nvcuda exposed so Streamline's DLSS-G
    # wrapper can be patched (#3059). Respect an explicit override (including 0).
    if [[ -n ${LARP_MFG_UNLOCKER:-} && ${LARP_MFG_UNLOCKER} != 0 && ! -v PROTON_NVIDIA_NVCUDA ]]; then
        export PROTON_NVIDIA_NVCUDA=1
    fi
    export STEAM_COMPAT_INSTALL_PATH=${STEAM_COMPAT_INSTALL_PATH:-$bin}
    expose_paths "$bin" "$shaders" "$data" "$cache" "$WINEPREFIX" "${extra_paths[@]}"
    if [[ -n $game_dir ]]; then expose_paths "$game_dir"; fi
else
    export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}d3d12,d3d12core,dxgi=n"
fi
export WINEDLLOVERRIDES="${WINEDLLOVERRIDES:+$WINEDLLOVERRIDES;}d3dcompiler_47=n"
# Pass a Windows path to avoid GE-Proton routing the CLI via a GUI shim
# which loses stdout and the process exit status.
cmd=("$command_path" "$(wine_path "$core_exe")" "${args[@]}")
if ((print_env)); then
    printf 'Runner=%s\nWINEPREFIX=%s\nLARP_DATA_DIR=%s\nLARP_CACHE_DIR=%s\nLARP_SHADER_REPLACE=%s\n' \
        "$runner" "$WINEPREFIX" "$LARP_DATA_DIR" "$LARP_CACHE_DIR" "$LARP_SHADER_REPLACE"
    if [[ $runner == proton ]]; then printf 'PROTONPATH=%s\n' "$PROTONPATH"; fi
    if [[ -n ${PROTON_NVIDIA_NVCUDA:-} ]]; then printf 'PROTON_NVIDIA_NVCUDA=%s\n' "$PROTON_NVIDIA_NVCUDA"; fi
    if [[ -n ${LARP_LOG_FILE:-} ]]; then printf 'LARP_LOG_FILE=%s\n' "$LARP_LOG_FILE"; fi
    if [[ -n ${LARP_DLSS_PATH:-} ]]; then printf 'LARP_DLSS_PATH=%s\n' "$LARP_DLSS_PATH"; fi
    if [[ -n ${LARP_STREAMLINE_DIR:-} ]]; then printf 'LARP_STREAMLINE_DIR=%s\n' "$LARP_STREAMLINE_DIR"; fi
    if [[ -n ${LARP_FSR_PATH:-} ]]; then printf 'LARP_FSR_PATH=%s\n' "$LARP_FSR_PATH"; fi
    if [[ -n ${LARP_XESS_PATH:-} ]]; then printf 'LARP_XESS_PATH=%s\n' "$LARP_XESS_PATH"; fi
    if [[ -n ${LARP_NR_PATH:-} ]]; then printf 'LARP_NR_PATH=%s\n' "$LARP_NR_PATH"; fi
    printf '%q ' "${cmd[@]}"
    printf '\n'
    exit 0
fi
mkdir -p -- "$data" "$cache" "$WINEPREFIX"
if [[ -n $sr_bin ]]; then
    sr_shm="$cache/spotify-radio-$$.shm"
    cleanup_spotify_radio() {
        if [[ -n ${sr_pid:-} ]]; then
            kill "$sr_pid" 2>/dev/null || true
            wait "$sr_pid" 2>/dev/null || true
        fi
        rm -f -- "${sr_shm:-}"
    }
    trap cleanup_spotify_radio EXIT INT TERM
    "$sr_bin" --shm "$sr_shm" --data-dir "$data/spotify-radio" --logo "$sr_logo" --parent-pid "$$" &
    sr_pid=$!
    export LARP_SPOTIFY_SHM
    LARP_SPOTIFY_SHM=$(wine_path "$sr_shm")
    cd -- "$data"
    rc=0
    "${cmd[@]}" || rc=$?
    exit "$rc"
fi
cd -- "$data"
exec "${cmd[@]}"

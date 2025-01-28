#!/usr/bin/env bash
set -eu -o pipefail

script=$0
testsdir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
: ${vmsdir:=$testsdir/../vms}
: ${bin:=$testsdir/../../target/release}
results=results/run_rust_parallel_all

rm -rf "$results"
mkdir -p "$results"

usage() {
	echo "Usage: $script [options]"
	echo "Options:"
	echo " -P <num>: Analyze with <num> parallel instances (default 1)"
	echo " --vm <vm>: Test this VM (default: vm_pmfs, vm_nova, vm_nova-protection)"
	echo " -g (n)one, (d)efault, (f)pt: Specify the used heuristic generator"
	echo " -(j)son: Create a JSON output instead of the default, human readable text"
	echo " -(v)erbose: Show verbose duration timings (always included in json)"
	echo " -(k)ernel-stacktrace: Always include kernel stacktrace in trace"
	echo " -(q)emu-tracer: Use the QEMU based tracer from permanent"
}

parallel=1
generator="default"
use_and_parse_json=false
options=()
vms=()

while [[ "${1-}" = -* ]]; do
	case "$1" in
	-P)
		parallel=$2
		shift
		;;
	-g)
		case "$2" in
		"n" | "d" | "f" | "none" | "default" | "fpt")
			generator="$2"
			shift
			;;
		*)
			usage
			exit 0
			;;
		esac
		;;
	--vm)
		vms+=("$2")
		shift
		;;
	-j | --json)
		use_and_parse_json=true
		echo "" >$results/rust_parallel_results.json
		;;
	-v | --verbose)
		options+=("--verbose")
		;;
	-k | --kernel-stacktrace)
		options+=("--kernel-stacktrace")
		;;
	-q | --qemu-tracer)
		options+=("--qemu-tracer")
		;;
	--help | -h | *)
		usage
		exit 0
		;;
	esac

	shift
done

if [[ "${#vms[@]}" -eq 0 ]]; then
	vms=("vm_pmfs" "vm_nova" "vm_nova-protection")
fi

for vm in "${vms[@]}"; do
	if ! [[ -e "$vmsdir/$vm.yaml" ]]; then
		echo >/dev/stderr "VM $vm does not exist in $vmsdir"
		exit 1
	fi
done

for vm in "${vms[@]}"; do
	if [ "$use_and_parse_json" = true ]; then
		jq -n ".${vm//[^[:alnum:]]/_} |= {results:[]}" >$results/empty_vm.json

		jq -s "add" $results/rust_parallel_results.json $results/empty_vm.json >$results/rust_parallel_results.json.tmp && mv $results/rust_parallel_results.json.tmp $results/rust_parallel_results.json

		find "$testsdir" -name "test_*.yaml" | xargs -Ipath basename path .yaml | xargs -Itestname -P "$parallel" "$bin/vinter_trace2img" analyze -g${generator} --json "${options[@]}" --output-dir "$results" "$vmsdir/$vm.yaml" "$testsdir/testname.yaml" | tee /dev/stderr | sed 's/"/\\"/g' | xargs -d'\n' -I fulljsonstring bash -c "j=\"fulljsonstring\"; jq \".${vm//[^[:alnum:]]/_}.results += [\"\$j\"]\" $results/rust_parallel_results.json > $results/rust_parallel_results.json.tmp && mv $results/rust_parallel_results.json.tmp $results/rust_parallel_results.json"

		t=$(jq "[.${vm//[^[:alnum:]]/_} | .results[] | .trace_ms] | reduce .[] as \$num (0; .+\$num)" $results/rust_parallel_results.json)

		c=$(jq "[.${vm//[^[:alnum:]]/_} | .results[] | .crash_image_ms] | reduce .[] as \$num (0; .+\$num)" $results/rust_parallel_results.json)

		s=$(jq "[.${vm//[^[:alnum:]]/_} | .results[] | .semantic_state_ms] | reduce .[] as \$num (0; .+\$num)" $results/rust_parallel_results.json)

		f=$(jq "[.${vm//[^[:alnum:]]/_} | .results[] | .total_ms] | reduce .[] as \$num (0; .+\$num)" $results/rust_parallel_results.json)

		jq ".${vm//[^[:alnum:]]/_} += {trace_ms: $t,crash_image_ms: $c,semantic_state_ms: $s,full_run_ms: $f}" $results/rust_parallel_results.json >$results/rust_parallel_results.json.tmp && mv $results/rust_parallel_results.json.tmp $results/rust_parallel_results.json

		sorted_results=$(jq ".${vm//[^[:alnum:]]/_}.results | sort_by(.test)" $results/rust_parallel_results.json)

		jq ".${vm//[^[:alnum:]]/_}.results = $sorted_results" $results/rust_parallel_results.json >$results/rust_parallel_results.json.tmp && mv $results/rust_parallel_results.json.tmp $results/rust_parallel_results.json
	else
		find "$testsdir" -name "test_*.yaml" | xargs -Ipath basename path .yaml | xargs -Itestname -P "$parallel" "$bin/vinter_trace2img" analyze -g${generator} "${options[@]}" --output-dir "$results" "$vmsdir/$vm.yaml" "$testsdir/testname.yaml"
	fi
done

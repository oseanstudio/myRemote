// Read counters for the dry-run receiver. CPU and wakeups are cumulative.
// Kernel socket counts include local sockets. Footprint and RSS are in bytes.
import Darwin
import Foundation

guard CommandLine.arguments.count == 2, let pid = Int32(CommandLine.arguments[1]), pid > 0 else { exit(2) }
var u = rusage_info_v4()
var timebase = mach_timebase_info_data_t()
var task = proc_taskinfo()
let size = Int32(MemoryLayout.size(ofValue: task))
let status = withUnsafeMutablePointer(to: &u) {
    $0.withMemoryRebound(to: rusage_info_t?.self, capacity: 1) {
        proc_pid_rusage(pid, RUSAGE_INFO_V4, $0)
    }
}
guard status == 0, mach_timebase_info(&timebase) == KERN_SUCCESS,
      proc_pidinfo(pid, PROC_PIDTASKINFO, 0, &task, size) == size else { exit(1) }
let fdSize = MemoryLayout<proc_fdinfo>.stride
let bytes = proc_pidinfo(pid, PROC_PIDLISTFDS, 0, nil, 0)
guard bytes > 0 else { exit(1) }
var fds = [proc_fdinfo](repeating: proc_fdinfo(), count: Int(bytes) / fdSize + 32)
let read = fds.withUnsafeMutableBytes { proc_pidinfo(pid, PROC_PIDLISTFDS, 0, $0.baseAddress, Int32($0.count)) }
guard read > 0, Int(read) < fds.count * fdSize else { exit(1) }
let open = fds.prefix(Int(read) / fdSize)
let sample: [String: Any] = [
    "cpu_ms": Double(u.ri_user_time + u.ri_system_time) * Double(timebase.numer) / Double(timebase.denom) / 1e6,
    "interrupt_wakeups": u.ri_interrupt_wkups, "package_wakeups": u.ri_pkg_idle_wkups,
    "instructions": u.ri_instructions, "footprint": u.ri_phys_footprint,
    "rss": u.ri_resident_size, "peak_footprint": u.ri_lifetime_max_phys_footprint,
    "threads": task.pti_threadnum, "fds": open.count,
    "sockets": open.filter { $0.proc_fdtype == PROX_FDTYPE_SOCKET }.count,
]
FileHandle.standardOutput.write(try JSONSerialization.data(withJSONObject: sample))

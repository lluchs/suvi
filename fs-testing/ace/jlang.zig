const std = @import("std");
const posix = std.posix;
const linux = std.os.linux;

const FileMap = std.StringHashMap(i32);

/// J-lang name → real file-system name
const name_table = std.StaticStringMap([:0]const u8).initComptime(.{
    .{ "test", "test" },
    .{ "A", "A" },
    .{ "AC", "A/C" },
    .{ "B", "B" },
    .{ "foo", "foo" },
    .{ "bar", "bar" },
    .{ "Afoo", "A/foo" },
    .{ "Abar", "A/bar" },
    .{ "Bfoo", "B/foo" },
    .{ "Bbar", "B/bar" },
    .{ "ACfoo", "A/C/foo" },
    .{ "ACbar", "A/C/bar" },
});

/// Convert J-lang name to real name; returns null if unknown.
fn jnameToReal(jname: []const u8) ?[:0]const u8 {
    return name_table.get(jname);
}

/// Parse a single line and execute it.
fn executeLine(allocator: std.mem.Allocator, file_map: *FileMap, line: []const u8) !void {
    var it = std.mem.tokenizeAny(u8, line, " \t");
    const cmd = it.next() orelse return; // blank line
    if (cmd[0] == '#') return; // comment

    if (std.mem.eql(u8, cmd, "open")) {
        const jname = it.next() orelse return error.MissingArg;
        const flags_str = it.next() orelse return error.MissingArg;
        const mode_str = it.next() orelse "0666";
        const real = jnameToReal(jname) orelse return error.BadJName;
        const flags = try parseOpenFlags(flags_str);
        const mode = try std.fmt.parseInt(u32, mode_str, 8);
        const fd = try posix.open(real, flags, mode);
        try file_map.put(try allocator.dupe(u8, jname), fd);
        return;
    }

    if (std.mem.eql(u8, cmd, "close")) {
        const jname = it.next() orelse return error.MissingArg;
        const kv = file_map.fetchRemove(jname) orelse return error.BadFd;
        posix.close(kv.value);
        allocator.free(kv.key);
        return;
    }

    if (std.mem.eql(u8, cmd, "mkdir")) {
        const jname = it.next() orelse return error.MissingArg;
        const mode_str = it.next() orelse "0777";
        const real = jnameToReal(jname) orelse return error.BadJName;
        const mode = try std.fmt.parseInt(u32, mode_str, 8);
        try posix.mkdir(real, mode);
        return;
    }

    if (std.mem.eql(u8, cmd, "opendir")) {
        // opendir in J-lang example also carries a mode; we treat it like open(O_DIRECTORY)
        const jname = it.next() orelse return error.MissingArg;
        const mode_str = it.next() orelse "0777";
        const real = jnameToReal(jname) orelse return error.BadJName;
        const mode = try std.fmt.parseInt(u32, mode_str, 8);
        const fd = try posix.open(real, .{ .ACCMODE = .RDONLY, .DIRECTORY = true }, mode);
        try file_map.put(try allocator.dupe(u8, jname), fd);
        return;
    }

    if (std.mem.eql(u8, cmd, "falloc")) {
        const jname = it.next() orelse return error.MissingArg;
        const mode_str = it.next() orelse return error.MissingArg;
        const off_str = it.next() orelse return error.MissingArg;
        const len_str = it.next() orelse return error.MissingArg;
        const fd = file_map.get(jname) orelse return error.BadFd;
        const offset = try std.fmt.parseInt(i64, off_str, 10);
        const len = try std.fmt.parseInt(i64, len_str, 10);
        const mode: i32 = if (std.mem.eql(u8, mode_str, "FALLOC_FL_KEEP_SIZE"))
            linux.FALLOC.FL_KEEP_SIZE
        else
            0;
        const rc = linux.fallocate(fd, mode, offset, len);
        switch (posix.errno(rc)) {
            .SUCCESS => return,
            // TODO: translate individual errors
            else => |err| return posix.unexpectedErrno(err),
        }
        return;
    }

    if (std.mem.eql(u8, cmd, "write")) {
        const jname = it.next() orelse return error.MissingArg;
        const off_str = it.next() orelse return error.MissingArg;
        const len_str = it.next() orelse return error.MissingArg;
        const fd = file_map.get(jname) orelse return error.BadFd;
        const offset = try std.fmt.parseInt(u64, off_str, 10);
        const len = try std.fmt.parseInt(u64, len_str, 10);
        const buf = try allocator.alloc(u8, len);
        defer allocator.free(buf);
        @memset(buf, 0x42); // arbitrary data
        const written = try posix.pwrite(fd, buf, offset);
        if (written != len) return error.ShortWrite;
        return;
    }

    if (std.mem.eql(u8, cmd, "dwrite")) {
        const jname = it.next() orelse return error.MissingArg;
        const off_str = it.next() orelse return error.MissingArg;
        const len_str = it.next() orelse return error.MissingArg;
        const real = jnameToReal(jname) orelse return error.BadJName;
        const oldfd = file_map.get(jname) orelse return error.BadFd;
        const offset = try std.fmt.parseInt(u64, off_str, 10);
        const len = try std.fmt.parseInt(u64, len_str, 10);
        // Re-open the file with O_DIRECT and O_SYNC.
        posix.close(oldfd);
        const fd: i32 = try posix.open(real, .{ .ACCMODE = .RDWR, .DIRECT = true, .SYNC = true }, 0o777);
        try file_map.put(jname, fd);
        // Write from an aligned buffer.
        const buf = try allocator.alignedAlloc(u8, .@"64", len);
        defer allocator.free(buf);
        @memset(buf, 0x42); // arbitrary data
        const written = try posix.pwrite(fd, buf, offset);
        if (written != len) return error.ShortWrite;
        return;
    }

    if (std.mem.eql(u8, cmd, "truncate")) {
        const jname = it.next() orelse return error.MissingArg;
        const len_str = it.next() orelse return error.MissingArg;
        const fd = file_map.get(jname) orelse return error.BadFd;
        const len = try std.fmt.parseInt(u64, len_str, 10);
        try posix.ftruncate(fd, len);
        return;
    }

    if (std.mem.eql(u8, cmd, "link")) {
        const jname1 = it.next() orelse return error.MissingArg;
        const jname2 = it.next() orelse return error.MissingArg;
        const real1 = jnameToReal(jname1) orelse return error.BadJName;
        const real2 = jnameToReal(jname2) orelse return error.BadJName;
        try posix.link(real1, real2);
        return;
    }

    if (std.mem.eql(u8, cmd, "symlink")) {
        const jname1 = it.next() orelse return error.MissingArg;
        const jname2 = it.next() orelse return error.MissingArg;
        const real1 = jnameToReal(jname1) orelse return error.BadJName;
        const real2 = jnameToReal(jname2) orelse return error.BadJName;
        try posix.symlink(real1, real2);
        return;
    }

    if (std.mem.eql(u8, cmd, "rename")) {
        const jname1 = it.next() orelse return error.MissingArg;
        const jname2 = it.next() orelse return error.MissingArg;
        const real1 = jnameToReal(jname1) orelse return error.BadJName;
        const real2 = jnameToReal(jname2) orelse return error.BadJName;
        try posix.rename(real1, real2);
        return;
    }

    if (std.mem.eql(u8, cmd, "remove")) {
        const jname = it.next() orelse return error.MissingArg;
        const real = jnameToReal(jname) orelse return error.BadJName;
        if (posix.unlink(real)) {
            // success - was a file
        } else |err| switch (err) {
            error.IsDir => try posix.rmdir(real),
            else => return err,
        }
        return;
    }

    if (std.mem.eql(u8, cmd, "unlink")) {
        const jname = it.next() orelse return error.MissingArg;
        const real = jnameToReal(jname) orelse return error.BadJName;
        try posix.unlink(real);
        return;
    }

    if (std.mem.eql(u8, cmd, "rmdir")) {
        const jname = it.next() orelse return error.MissingArg;
        const real = jnameToReal(jname) orelse return error.BadJName;
        try posix.rmdir(real);
        return;
    }

    if (std.mem.eql(u8, cmd, "checkpoint")) {
        const ch_str = it.next() orelse return error.MissingArg;
        const res = try std.process.Child.run(.{
            .allocator = allocator,
            .argv = &[_][]const u8{"hypercall", "checkpoint", ch_str},
        });
        allocator.free(res.stdout);
        allocator.free(res.stderr);
        return;
    }

    return error.UnknownCmd;
}

/// Parse OR-ed open flags like "O_RDWR|O_CREAT"
fn parseOpenFlags(s: []const u8) !posix.O {
    var res: posix.O = .{};
    var it = std.mem.tokenizeAny(u8, s, "|");
    while (it.next()) |tok| {
        if (std.mem.eql(u8, tok, "O_RDONLY")) {
            res.ACCMODE = .RDONLY;
        } else if (std.mem.eql(u8, tok, "O_RDWR")) {
            res.ACCMODE = .RDWR;
        } else if (std.mem.eql(u8, tok, "O_CREAT")) {
            res.CREAT = true;
        } else return error.BadFlag;
    }
    return res;
}

/// Close every fd still stored in file_map and clear the map.
fn closeAllFiles(allocator: std.mem.Allocator, file_map: *FileMap) void {
    var it = file_map.iterator();
    while (it.next()) |entry| {
        posix.close(entry.value_ptr.*);
        allocator.free(entry.key_ptr.*);
    }
    file_map.clearRetainingCapacity();
}

pub fn main() !void {
    var gpa = std.heap.GeneralPurposeAllocator(.{}){};
    const allocator = gpa.allocator();
    defer _ = gpa.deinit();

    var file_map = FileMap.init(allocator);
    defer {
        closeAllFiles(allocator, &file_map);
        file_map.deinit();
    }

    var buf: [1024]u8 = undefined;
    var stdin_reader = std.fs.File.stdin().reader(&buf);
    const stdin = &stdin_reader.interface;
    while (stdin.takeDelimiterExclusive('\n')) |line| {
        executeLine(allocator, &file_map, std.mem.trim(u8, line, " \r")) catch |e| {
            std.debug.print("error: {} on line: {s}\n", .{ e, line });
            std.process.exit(1);
        };
    } else |err| if (err != error.EndOfStream) return err;
}

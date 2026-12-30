// agy-ptc-runtime version=0.2.1 source-hash=c44a211604963197
"use strict";
var __getOwnPropNames = Object.getOwnPropertyNames;
var __commonJS = (cb, mod) => function __require() {
  try {
    return mod || (0, cb[__getOwnPropNames(cb)[0]])((mod = { exports: {} }).exports, mod), mod.exports;
  } catch (e) {
    throw mod = 0, e;
  }
};

// src/payload.cjs
var require_payload = __commonJS({
  "src/payload.cjs"(exports2, module2) {
    "use strict";
    var fs = require("node:fs");
    function readAllStdin() {
      const chunks = [];
      const buf = Buffer.alloc(64 * 1024);
      for (; ; ) {
        let n;
        try {
          n = fs.readSync(0, buf, 0, buf.length, null);
        } catch (e) {
          if (e.code === "EOF") break;
          if (e.code === "EAGAIN") continue;
          throw e;
        }
        if (n === 0) break;
        chunks.push(Buffer.from(buf.subarray(0, n)));
      }
      return Buffer.concat(chunks).toString("utf8");
    }
    function readPayload2() {
      return JSON.parse(readAllStdin());
    }
    module2.exports = { readPayload: readPayload2 };
  }
});

// src/console.cjs
var require_console = __commonJS({
  "src/console.cjs"(exports2, module2) {
    "use strict";
    var { Console } = require("node:console");
    function installConsole2() {
      globalThis.console = new Console({ stdout: process.stdout, stderr: process.stdout, colorMode: false });
      process.stderr.write = process.stdout.write.bind(process.stdout);
    }
    module2.exports = { installConsole: installConsole2 };
  }
});

// src/program.cjs
var require_program = __commonJS({
  "src/program.cjs"(exports2, module2) {
    "use strict";
    var vm = require("node:vm");
    var PROGRAM_FILENAME = "<agy-ptc-program>";
    var COMPILE_LINE_RE = /^<agy-ptc-program>:(\d+)/;
    var FRAME_LINE_RE = /^\s+at\s+.*<agy-ptc-program>:(\d+)(?::\d+)?\)?$/;
    var DEFAULT_DYNAMIC_LOADER = vm.constants?.USE_MAIN_CONTEXT_DEFAULT_LOADER;
    var LOADER_WARNING = "vm.USE_MAIN_CONTEXT_DEFAULT_LOADER is an experimental feature and might change at any time";
    var programLines = 0;
    var compileSyntaxErrors = /* @__PURE__ */ new WeakSet();
    async function warmupDynamicImport2() {
      if (DEFAULT_DYNAMIC_LOADER === void 0) return;
      const origEmitWarning = process.emitWarning;
      process.emitWarning = function emitWarning(...args) {
        if (args.length <= 4 && args[0] === LOADER_WARNING && args[1] === "ExperimentalWarning" && args[2] === void 0 && args[3] === void 0) {
          return;
        }
        return Reflect.apply(origEmitWarning, this, args);
      };
      try {
        await new vm.Script("import('node:path')", {
          importModuleDynamically: DEFAULT_DYNAMIC_LOADER
        }).runInThisContext();
      } finally {
        process.emitWarning = origEmitWarning;
      }
    }
    function compile(code) {
      programLines = code.split(new RegExp("\r\n|[\n\r" + String.fromCharCode(8232, 8233) + "]")).length;
      const options = {
        filename: PROGRAM_FILENAME,
        lineOffset: -1
      };
      if (DEFAULT_DYNAMIC_LOADER !== void 0) {
        options.importModuleDynamically = DEFAULT_DYNAMIC_LOADER;
      }
      return new vm.Script("(async () => {\n" + code + "\n})", options).runInThisContext();
    }
    async function runProgram2(code) {
      let fn;
      try {
        fn = compile(code);
      } catch (err) {
        if (err instanceof SyntaxError) {
          compileSyntaxErrors.add(err);
          if (compileErrorLine(err) > programLines) err.message = "Unexpected end of input";
        }
        throw err;
      }
      return await fn();
    }
    function isCompileSyntaxError2(err) {
      return !!(err && typeof err === "object" && compileSyntaxErrors.has(err));
    }
    function compileErrorLine(err) {
      try {
        const m = String(err.stack ?? "").match(COMPILE_LINE_RE);
        return m ? Number(m[1]) : 0;
      } catch {
        return 0;
      }
    }
    function stripHeaderCandidate(stack, header) {
      if (stack === header) return "";
      if (stack.startsWith(header + "\n")) return stack.slice(header.length + 1);
      const marker = `

${header}`;
      const idx = stack.indexOf(marker);
      if (idx !== -1) {
        const after = idx + marker.length;
        if (after === stack.length) return "";
        if (stack[after] === "\n") return stack.slice(after + 1);
      }
      return null;
    }
    function stripErrorHeader(err, stack) {
      const name = typeof err.name === "string" && err.name ? err.name : "Error";
      const message = typeof err.message === "string" ? err.message : String(err.message ?? "");
      const primary = message ? `${name}: ${message}` : name;
      const strippedPrimary = stripHeaderCandidate(stack, primary);
      if (strippedPrimary !== null) return strippedPrimary;
      const code = typeof err.code === "string" ? err.code : "";
      if (code) {
        const coded = message ? `${name} [${code}]: ${message}` : `${name} [${code}]`;
        const strippedCoded = stripHeaderCandidate(stack, coded);
        if (strippedCoded !== null) return strippedCoded;
      }
      return stack;
    }
    function runtimeErrorLine(err) {
      const stack = String(err.stack ?? "");
      if (!stack) return 0;
      const frames = stripErrorHeader(err, stack);
      if (!frames) return 0;
      for (const line of frames.split(/\r?\n/)) {
        const m = line.match(FRAME_LINE_RE);
        if (m) return Number(m[1]);
      }
      return 0;
    }
    function errorLine(err) {
      let line;
      try {
        if (!(err instanceof Error)) return null;
        line = isCompileSyntaxError2(err) ? compileErrorLine(err) : runtimeErrorLine(err);
      } catch {
        return null;
      }
      if (!line) return null;
      return Math.max(1, Math.min(line, programLines || line));
    }
    module2.exports = { warmupDynamicImport: warmupDynamicImport2, runProgram: runProgram2, errorLine, isCompileSyntaxError: isCompileSyntaxError2 };
  }
});

// src/errors.cjs
var require_errors = __commonJS({
  "src/errors.cjs"(exports2, module2) {
    "use strict";
    var { isNativeError } = require("node:util/types");
    var errorCodes = /* @__PURE__ */ new WeakMap();
    function tagError(err, code) {
      if (err && typeof err === "object") errorCodes.set(err, code);
      return err;
    }
    function getErrorCode2(err) {
      return err && typeof err === "object" ? errorCodes.get(err) ?? null : null;
    }
    var FS_CODES = /* @__PURE__ */ new Set([
      "ENOENT",
      "EACCES",
      "EPERM",
      "EISDIR",
      "ENOTDIR",
      "EEXIST",
      "EBUSY",
      "EMFILE",
      "ENFILE",
      "ENOSPC",
      "EINVAL",
      "ENOTEMPTY",
      "EXDEV",
      "ENAMETOOLONG",
      "EROFS",
      "ELOOP",
      "EBADF"
    ]);
    var FS_PATH_SYSCALLS = /* @__PURE__ */ new Set([
      "open",
      "stat",
      "lstat",
      "scandir",
      "mkdir",
      "mkdtemp",
      "rmdir",
      "unlink",
      "rename",
      "copyfile",
      "access",
      "chmod",
      "chown",
      "realpath",
      "readlink",
      "symlink",
      "link",
      "truncate",
      "utime",
      "watch"
    ]);
    var FS_FD_SYSCALLS = /* @__PURE__ */ new Set([
      "read",
      "write",
      "fstat",
      "opendir",
      "ftruncate",
      "close",
      "fsync",
      "fdatasync",
      "futime",
      "fchmod",
      "fchown"
    ]);
    var CP_SYSCALL_RE = /^(?:spawn|spawnSync|execFile|execFileSync)(?: |$)/;
    var NATIVE_CTOR_RE = /^function (SyntaxError|TypeError|ReferenceError|RangeError|Error)\(\) \{ \[native code\] \}$/;
    var SUBCODE_BY_CTOR = {
      SyntaxError: "syntax_error",
      TypeError: "type_error",
      ReferenceError: "reference_error",
      RangeError: "range_error"
    };
    function isFsError(err, code, syscall) {
      if (code.startsWith("ERR_FS_")) return true;
      if (!FS_CODES.has(code)) return false;
      return FS_FD_SYSCALLS.has(syscall) || FS_PATH_SYSCALLS.has(syscall) && typeof err.path === "string";
    }
    function nativeCtorName(proto) {
      if (proto === null || !Object.hasOwn(proto, "constructor") || typeof proto.constructor !== "function") return void 0;
      return NATIVE_CTOR_RE.exec(Function.prototype.toString.call(proto.constructor))?.[1];
    }
    function classifyUserError(err) {
      try {
        if (!isNativeError(err)) return "other";
        const { code, syscall } = err;
        if (typeof code === "string") {
          if (code === "MODULE_NOT_FOUND" || code === "ERR_MODULE_NOT_FOUND") return "module_not_found";
          if (isFsError(err, code, syscall)) return "fs_error";
          if (code === "ERR_ASSERTION") return "assertion_error";
          if (code.startsWith("ERR_CHILD_PROCESS_") || typeof syscall === "string" && CP_SYSCALL_RE.test(syscall)) {
            return "child_process_error";
          }
        }
        const proto = Object.getPrototypeOf(err);
        const ctorName = nativeCtorName(proto);
        if (ctorName === void 0 || err.name !== ctorName) return "other";
        if (ctorName !== "Error") return SUBCODE_BY_CTOR[ctorName];
        const base = Object.getPrototypeOf(proto);
        if (base === null || Object.getPrototypeOf(base) !== null) return "other";
        if (code === void 0) {
          const { pid, output, status, signal: signal2 } = err;
          if (Number.isInteger(pid) && Array.isArray(output) && (Number.isInteger(status) && status !== 0 || typeof signal2 === "string")) {
            return "child_process_error";
          }
          return "thrown_error";
        }
        const { cmd, killed, signal } = err;
        if (typeof cmd === "string" && typeof killed === "boolean" && (Number.isInteger(code) && code !== 0 || code === null && typeof signal === "string")) {
          return "child_process_error";
        }
        return "other";
      } catch {
        return "other";
      }
    }
    module2.exports = { tagError, getErrorCode: getErrorCode2, classifyUserError };
  }
});

// src/result.cjs
var require_result = __commonJS({
  "src/result.cjs"(exports2, module2) {
    "use strict";
    var fs = require("node:fs");
    var { errorLine } = require_program();
    var { classifyUserError } = require_errors();
    var RUNTIME_VERSION = true ? "0.2.1" : "dev";
    var RETURN_CAP = (() => {
      const max = 32 * 1024 * 1024;
      const n = Number.parseInt(process.env.AGY_PTC_TEST_RETURN_CAP_BYTES, 10);
      return n >= 0 && n < max ? n : max;
    })();
    var paths = null;
    var metaWritten = false;
    var unclean = false;
    var statsProvider = null;
    var stashProvider = null;
    var commitHook = null;
    function init(payload2) {
      paths = { meta: payload2.metaPath, ret: payload2.returnPath };
    }
    function setStatsProvider(fn) {
      statsProvider = fn;
    }
    function setStashProvider(fn) {
      stashProvider = fn;
    }
    function setCommitHook(fn) {
      commitHook = fn;
    }
    function markUnclean() {
      unclean = true;
    }
    function writeMeta(meta) {
      if (metaWritten) return false;
      metaWritten = true;
      if (commitHook) commitHook();
      const stats = statsProvider ? statsProvider() : void 0;
      const stash2 = stashProvider ? stashProvider() : void 0;
      const all = {
        runtimeVersion: RUNTIME_VERSION,
        ...meta,
        ...unclean && { unclean: true },
        ...stats !== void 0 && { stats },
        ...stash2 !== void 0 && { stash: stash2 }
      };
      fs.writeFileSync(paths.meta, JSON.stringify(all));
      return true;
    }
    function formatReturn(value) {
      if (value === void 0) return void 0;
      if (typeof value === "string") return value;
      if (value instanceof Error) return String(value.message);
      try {
        const s = JSON.stringify(value);
        if (s !== void 0) return s;
      } catch {
      }
      return inspect(value);
    }
    function inspect(value) {
      try {
        return require("node:util").inspect(value, { breakLength: Infinity, depth: 8 });
      } catch {
        return String(value);
      }
    }
    var realExit = process.exit.bind(process);
    function exitAfterFlush(code) {
      process.stdout.write("", () => realExit(code));
    }
    function exited(code) {
      writeMeta({ status: "completed", hasReturn: false, exitCode: code });
    }
    function complete(value) {
      if (metaWritten) return;
      const text = formatReturn(value);
      let truncated = false;
      if (text !== void 0) {
        let buf = Buffer.from(text.length > RETURN_CAP ? text.slice(0, RETURN_CAP + 1) : text, "utf8");
        if (buf.length > RETURN_CAP) {
          let end = RETURN_CAP;
          while (end > 0 && (buf[end] & 192) === 128) end--;
          buf = buf.subarray(0, end);
          truncated = true;
        }
        try {
          fs.writeFileSync(paths.ret, buf);
        } catch (err) {
          fail(err, "return_write_failed");
          return;
        }
      }
      writeMeta({ status: "completed", hasReturn: text !== void 0, ...truncated && { returnTruncated: true } });
      exitAfterFlush(0);
    }
    function readText(err, key) {
      try {
        const value = err[key];
        return value ? String(value) : "";
      } catch {
        return "";
      }
    }
    function describeError(err) {
      try {
        if (err instanceof Error) {
          const name = readText(err, "name") || "Error";
          const message = readText(err, "message");
          return message ? `${name}: ${message}` : name;
        }
        if (typeof err === "string") return err;
        return inspect(err);
      } catch {
        return "unknown error (its properties could not be read)";
      }
    }
    function fail(err, errorCode) {
      const meta = {
        status: "error",
        message: describeError(err),
        line: errorLine(err),
        ...errorCode ? { errorCode } : {},
        ...errorCode === "user_runtime_error" && { errorSubcode: classifyUserError(err) }
      };
      if (!writeMeta(meta)) return;
      exitAfterFlush(1);
    }
    function unfinished() {
      const message = "program did not finish: the event loop became empty while the program was still awaiting (e.g. a Promise that never settles)";
      if (!writeMeta({ status: "unfinished", message, line: null })) return;
      exitAfterFlush(1);
    }
    module2.exports = { init, setStatsProvider, setStashProvider, setCommitHook, complete, fail, exited, unfinished, markUnclean };
  }
});

// node_modules/isexe/windows.js
var require_windows = __commonJS({
  "node_modules/isexe/windows.js"(exports2, module2) {
    module2.exports = isexe;
    isexe.sync = sync;
    var fs = require("fs");
    function checkPathExt(path, options) {
      var pathext = options.pathExt !== void 0 ? options.pathExt : process.env.PATHEXT;
      if (!pathext) {
        return true;
      }
      pathext = pathext.split(";");
      if (pathext.indexOf("") !== -1) {
        return true;
      }
      for (var i = 0; i < pathext.length; i++) {
        var p = pathext[i].toLowerCase();
        if (p && path.substr(-p.length).toLowerCase() === p) {
          return true;
        }
      }
      return false;
    }
    function checkStat(stat, path, options) {
      if (!stat.isSymbolicLink() && !stat.isFile()) {
        return false;
      }
      return checkPathExt(path, options);
    }
    function isexe(path, options, cb) {
      fs.stat(path, function(er, stat) {
        cb(er, er ? false : checkStat(stat, path, options));
      });
    }
    function sync(path, options) {
      return checkStat(fs.statSync(path), path, options);
    }
  }
});

// node_modules/isexe/mode.js
var require_mode = __commonJS({
  "node_modules/isexe/mode.js"(exports2, module2) {
    module2.exports = isexe;
    isexe.sync = sync;
    var fs = require("fs");
    function isexe(path, options, cb) {
      fs.stat(path, function(er, stat) {
        cb(er, er ? false : checkStat(stat, options));
      });
    }
    function sync(path, options) {
      return checkStat(fs.statSync(path), options);
    }
    function checkStat(stat, options) {
      return stat.isFile() && checkMode(stat, options);
    }
    function checkMode(stat, options) {
      var mod = stat.mode;
      var uid = stat.uid;
      var gid = stat.gid;
      var myUid = options.uid !== void 0 ? options.uid : process.getuid && process.getuid();
      var myGid = options.gid !== void 0 ? options.gid : process.getgid && process.getgid();
      var u = parseInt("100", 8);
      var g = parseInt("010", 8);
      var o = parseInt("001", 8);
      var ug = u | g;
      var ret = mod & o || mod & g && gid === myGid || mod & u && uid === myUid || mod & ug && myUid === 0;
      return ret;
    }
  }
});

// node_modules/isexe/index.js
var require_isexe = __commonJS({
  "node_modules/isexe/index.js"(exports2, module2) {
    var fs = require("fs");
    var core;
    if (process.platform === "win32" || global.TESTING_WINDOWS) {
      core = require_windows();
    } else {
      core = require_mode();
    }
    module2.exports = isexe;
    isexe.sync = sync;
    function isexe(path, options, cb) {
      if (typeof options === "function") {
        cb = options;
        options = {};
      }
      if (!cb) {
        if (typeof Promise !== "function") {
          throw new TypeError("callback not provided");
        }
        return new Promise(function(resolve, reject) {
          isexe(path, options || {}, function(er, is) {
            if (er) {
              reject(er);
            } else {
              resolve(is);
            }
          });
        });
      }
      core(path, options || {}, function(er, is) {
        if (er) {
          if (er.code === "EACCES" || options && options.ignoreErrors) {
            er = null;
            is = false;
          }
        }
        cb(er, is);
      });
    }
    function sync(path, options) {
      try {
        return core.sync(path, options || {});
      } catch (er) {
        if (options && options.ignoreErrors || er.code === "EACCES") {
          return false;
        } else {
          throw er;
        }
      }
    }
  }
});

// node_modules/which/which.js
var require_which = __commonJS({
  "node_modules/which/which.js"(exports2, module2) {
    var isWindows = process.platform === "win32" || process.env.OSTYPE === "cygwin" || process.env.OSTYPE === "msys";
    var path = require("path");
    var COLON = isWindows ? ";" : ":";
    var isexe = require_isexe();
    var getNotFoundError = (cmd) => Object.assign(new Error(`not found: ${cmd}`), { code: "ENOENT" });
    var getPathInfo = (cmd, opt) => {
      const colon = opt.colon || COLON;
      const pathEnv = cmd.match(/\//) || isWindows && cmd.match(/\\/) ? [""] : [
        // windows always checks the cwd first
        ...isWindows ? [process.cwd()] : [],
        ...(opt.path || process.env.PATH || /* istanbul ignore next: very unusual */
        "").split(colon)
      ];
      const pathExtExe = isWindows ? opt.pathExt || process.env.PATHEXT || ".EXE;.CMD;.BAT;.COM" : "";
      const pathExt = isWindows ? pathExtExe.split(colon) : [""];
      if (isWindows) {
        if (cmd.indexOf(".") !== -1 && pathExt[0] !== "")
          pathExt.unshift("");
      }
      return {
        pathEnv,
        pathExt,
        pathExtExe
      };
    };
    var which = (cmd, opt, cb) => {
      if (typeof opt === "function") {
        cb = opt;
        opt = {};
      }
      if (!opt)
        opt = {};
      const { pathEnv, pathExt, pathExtExe } = getPathInfo(cmd, opt);
      const found = [];
      const step = (i) => new Promise((resolve, reject) => {
        if (i === pathEnv.length)
          return opt.all && found.length ? resolve(found) : reject(getNotFoundError(cmd));
        const ppRaw = pathEnv[i];
        const pathPart = /^".*"$/.test(ppRaw) ? ppRaw.slice(1, -1) : ppRaw;
        const pCmd = path.join(pathPart, cmd);
        const p = !pathPart && /^\.[\\\/]/.test(cmd) ? cmd.slice(0, 2) + pCmd : pCmd;
        resolve(subStep(p, i, 0));
      });
      const subStep = (p, i, ii) => new Promise((resolve, reject) => {
        if (ii === pathExt.length)
          return resolve(step(i + 1));
        const ext = pathExt[ii];
        isexe(p + ext, { pathExt: pathExtExe }, (er, is) => {
          if (!er && is) {
            if (opt.all)
              found.push(p + ext);
            else
              return resolve(p + ext);
          }
          return resolve(subStep(p, i, ii + 1));
        });
      });
      return cb ? step(0).then((res) => cb(null, res), cb) : step(0);
    };
    var whichSync = (cmd, opt) => {
      opt = opt || {};
      const { pathEnv, pathExt, pathExtExe } = getPathInfo(cmd, opt);
      const found = [];
      for (let i = 0; i < pathEnv.length; i++) {
        const ppRaw = pathEnv[i];
        const pathPart = /^".*"$/.test(ppRaw) ? ppRaw.slice(1, -1) : ppRaw;
        const pCmd = path.join(pathPart, cmd);
        const p = !pathPart && /^\.[\\\/]/.test(cmd) ? cmd.slice(0, 2) + pCmd : pCmd;
        for (let j = 0; j < pathExt.length; j++) {
          const cur = p + pathExt[j];
          try {
            const is = isexe.sync(cur, { pathExt: pathExtExe });
            if (is) {
              if (opt.all)
                found.push(cur);
              else
                return cur;
            }
          } catch (ex) {
          }
        }
      }
      if (opt.all && found.length)
        return found;
      if (opt.nothrow)
        return null;
      throw getNotFoundError(cmd);
    };
    module2.exports = which;
    which.sync = whichSync;
  }
});

// node_modules/path-key/index.js
var require_path_key = __commonJS({
  "node_modules/path-key/index.js"(exports2, module2) {
    "use strict";
    var pathKey = (options = {}) => {
      const environment = options.env || process.env;
      const platform = options.platform || process.platform;
      if (platform !== "win32") {
        return "PATH";
      }
      return Object.keys(environment).reverse().find((key) => key.toUpperCase() === "PATH") || "Path";
    };
    module2.exports = pathKey;
    module2.exports.default = pathKey;
  }
});

// node_modules/cross-spawn/lib/util/resolveCommand.js
var require_resolveCommand = __commonJS({
  "node_modules/cross-spawn/lib/util/resolveCommand.js"(exports2, module2) {
    "use strict";
    var path = require("path");
    var which = require_which();
    var getPathKey = require_path_key();
    function getPathExt(env) {
      const key = Object.keys(env).find((name) => name.toUpperCase() === "PATHEXT");
      return key ? env[key] : void 0;
    }
    function resolveCommandAttempt(parsed, withoutPathExt) {
      const env = parsed.options.env || process.env;
      const cwd = process.cwd();
      const hasCustomCwd = parsed.options.cwd != null;
      const shouldSwitchCwd = hasCustomCwd && process.chdir !== void 0 && !process.chdir.disabled;
      if (shouldSwitchCwd) {
        try {
          process.chdir(parsed.options.cwd);
        } catch (err) {
        }
      }
      let resolved;
      try {
        resolved = which.sync(parsed.command, {
          path: env[getPathKey({ env })],
          pathExt: withoutPathExt ? path.delimiter : getPathExt(env)
        });
      } catch (e) {
      } finally {
        if (shouldSwitchCwd) {
          process.chdir(cwd);
        }
      }
      if (resolved) {
        resolved = path.resolve(hasCustomCwd ? parsed.options.cwd : "", resolved);
      }
      return resolved;
    }
    function resolveCommand(parsed) {
      return resolveCommandAttempt(parsed) || resolveCommandAttempt(parsed, true);
    }
    module2.exports = resolveCommand;
  }
});

// node_modules/cross-spawn/lib/util/escape.js
var require_escape = __commonJS({
  "node_modules/cross-spawn/lib/util/escape.js"(exports2, module2) {
    "use strict";
    var metaCharsRegExp = /([()\][!^"`<>&|;, *?])/g;
    var lineBreakRegExp = /[\r\n]/;
    function assertNoLineBreaks(arg) {
      if (lineBreakRegExp.test(arg)) {
        throw new TypeError("The command and its arguments cannot contain line breaks when executed through cmd.exe");
      }
    }
    function escapePercent(arg) {
      return arg.replace(/%/g, "%%cd:~,%");
    }
    function quoteArgument(arg, escapedQuote) {
      let quoted = '"';
      let backslashes = 0;
      for (const char of arg) {
        if (char === "\\") {
          backslashes += 1;
          continue;
        }
        if (char === '"') {
          quoted += "\\".repeat(backslashes * 2) + escapedQuote;
        } else {
          quoted += "\\".repeat(backslashes) + char;
        }
        backslashes = 0;
      }
      return `${quoted}${"\\".repeat(backslashes * 2)}"`;
    }
    function escapeCommand(arg) {
      assertNoLineBreaks(arg);
      return `"${escapePercent(arg)}"`;
    }
    function escapeArgument(arg) {
      arg = `${arg}`;
      assertNoLineBreaks(arg);
      arg = quoteArgument(arg, '\\"');
      arg = escapePercent(arg.replace(metaCharsRegExp, "^$1"));
      return arg;
    }
    function escapeBatchCommand(arg) {
      assertNoLineBreaks(arg);
      return `"${escapePercent(arg)}"`;
    }
    function escapeBatchArgument(arg) {
      arg = `${arg}`;
      assertNoLineBreaks(arg);
      return escapePercent(quoteArgument(arg, '""'));
    }
    module2.exports.command = escapeCommand;
    module2.exports.argument = escapeArgument;
    module2.exports.batchCommand = escapeBatchCommand;
    module2.exports.batchArgument = escapeBatchArgument;
  }
});

// node_modules/shebang-regex/index.js
var require_shebang_regex = __commonJS({
  "node_modules/shebang-regex/index.js"(exports2, module2) {
    "use strict";
    module2.exports = /^#!(.*)/;
  }
});

// node_modules/shebang-command/index.js
var require_shebang_command = __commonJS({
  "node_modules/shebang-command/index.js"(exports2, module2) {
    "use strict";
    var shebangRegex = require_shebang_regex();
    module2.exports = (string = "") => {
      const match = string.match(shebangRegex);
      if (!match) {
        return null;
      }
      const [path, argument] = match[0].replace(/#! ?/, "").split(" ");
      const binary = path.split("/").pop();
      if (binary === "env") {
        return argument;
      }
      return argument ? `${binary} ${argument}` : binary;
    };
  }
});

// node_modules/cross-spawn/lib/util/readShebang.js
var require_readShebang = __commonJS({
  "node_modules/cross-spawn/lib/util/readShebang.js"(exports2, module2) {
    "use strict";
    var fs = require("fs");
    var shebangCommand = require_shebang_command();
    function readShebang(command) {
      const size = 150;
      const buffer = Buffer.alloc(size);
      let fd;
      try {
        fd = fs.openSync(command, "r");
        fs.readSync(fd, buffer, 0, size, 0);
      } catch (e) {
      } finally {
        if (fd !== void 0) {
          try {
            fs.closeSync(fd);
          } catch (e) {
          }
        }
      }
      return shebangCommand(buffer.toString());
    }
    module2.exports = readShebang;
  }
});

// node_modules/cross-spawn/lib/parse.js
var require_parse = __commonJS({
  "node_modules/cross-spawn/lib/parse.js"(exports2, module2) {
    "use strict";
    var path = require("path");
    var resolveCommand = require_resolveCommand();
    var escape = require_escape();
    var readShebang = require_readShebang();
    var isWin = process.platform === "win32";
    var isExecutableRegExp = /\.(?:com|exe)$/i;
    var isBatchFileRegExp = /\.(?:bat|cmd)$/i;
    var trailingDotsAndSpacesRegExp = /[.\s]+$/;
    function detectShebang(parsed) {
      parsed.file = resolveCommand(parsed);
      const shebang = parsed.file && readShebang(parsed.file);
      if (shebang) {
        parsed.args.unshift(parsed.file);
        parsed.command = shebang;
        return resolveCommand(parsed);
      }
      return parsed.file;
    }
    function isBatchFile(parsed, commandFile) {
      if (commandFile) {
        return isBatchFileRegExp.test(commandFile.replace(trailingDotsAndSpacesRegExp, ""));
      }
      const command = parsed.command.replace(trailingDotsAndSpacesRegExp, "");
      const file = command !== parsed.command ? resolveCommand(Object.assign({}, parsed, { command })) : null;
      return isBatchFileRegExp.test(file || command);
    }
    function parseNonShell(parsed) {
      if (!isWin) {
        return parsed;
      }
      parsed.command = parsed.command.replace(/"/g, "");
      const commandFile = detectShebang(parsed);
      const needsShell = !isExecutableRegExp.test(commandFile);
      if (parsed.options.forceShell || needsShell) {
        parsed.command = path.normalize(parsed.command);
        if (isBatchFile(parsed, commandFile)) {
          parsed.command = escape.batchCommand(commandFile ? path.normalize(commandFile) : parsed.command);
          parsed.args = parsed.args.map((arg) => escape.batchArgument(arg));
        } else {
          parsed.command = escape.command(parsed.command);
          parsed.args = parsed.args.map((arg) => escape.argument(arg));
        }
        const shellCommand = [parsed.command].concat(parsed.args).join(" ");
        parsed.args = ["/d", "/e:on", "/v:off", "/s", "/c", `"${shellCommand}"`];
        parsed.command = process.env.comspec || "cmd.exe";
        parsed.options.windowsVerbatimArguments = true;
      }
      return parsed;
    }
    function parse(command, args, options) {
      if (args && !Array.isArray(args)) {
        options = args;
        args = null;
      }
      args = args ? args.slice(0) : [];
      options = Object.assign({}, options);
      const parsed = {
        command,
        args,
        options,
        file: void 0,
        original: {
          command,
          args
        }
      };
      return options.shell ? parsed : parseNonShell(parsed);
    }
    module2.exports = parse;
  }
});

// node_modules/cross-spawn/lib/enoent.js
var require_enoent = __commonJS({
  "node_modules/cross-spawn/lib/enoent.js"(exports2, module2) {
    "use strict";
    var isWin = process.platform === "win32";
    function notFoundError(original, syscall) {
      return Object.assign(new Error(`${syscall} ${original.command} ENOENT`), {
        code: "ENOENT",
        errno: "ENOENT",
        syscall: `${syscall} ${original.command}`,
        path: original.command,
        spawnargs: original.args
      });
    }
    function hookChildProcess(cp, parsed) {
      if (!isWin) {
        return;
      }
      const originalEmit = cp.emit;
      cp.emit = function(name, arg1) {
        if (name === "exit") {
          const err = verifyENOENT(arg1, parsed);
          if (err) {
            return originalEmit.call(cp, "error", err);
          }
        }
        return originalEmit.apply(cp, arguments);
      };
    }
    function verifyENOENT(status, parsed) {
      if (isWin && status === 1 && !parsed.file) {
        return notFoundError(parsed.original, "spawn");
      }
      return null;
    }
    function verifyENOENTSync(status, parsed) {
      if (isWin && status === 1 && !parsed.file) {
        return notFoundError(parsed.original, "spawnSync");
      }
      return null;
    }
    module2.exports = {
      hookChildProcess,
      verifyENOENT,
      verifyENOENTSync,
      notFoundError
    };
  }
});

// node_modules/cross-spawn/index.js
var require_cross_spawn = __commonJS({
  "node_modules/cross-spawn/index.js"(exports2, module2) {
    "use strict";
    var cp = require("child_process");
    var parse = require_parse();
    var enoent = require_enoent();
    function spawn(command, args, options) {
      const parsed = parse(command, args, options);
      const spawned = cp.spawn(parsed.command, parsed.args, parsed.options);
      enoent.hookChildProcess(spawned, parsed);
      return spawned;
    }
    function spawnSync(command, args, options) {
      const parsed = parse(command, args, options);
      const result2 = cp.spawnSync(parsed.command, parsed.args, parsed.options);
      result2.error = result2.error || enoent.verifyENOENTSync(result2.status, parsed);
      return result2;
    }
    module2.exports = spawn;
    module2.exports.spawn = spawn;
    module2.exports.sync = spawnSync;
    module2.exports._parse = parse;
    module2.exports._enoent = enoent;
  }
});

// src/helper.cjs
var require_helper = __commonJS({
  "src/helper.cjs"(exports2, module2) {
    "use strict";
    var crossSpawn = require_cross_spawn();
    var { tagError } = require_errors();
    var stats = {
      run: 0,
      pwsh: 0,
      bash: 0,
      nonZero: 0,
      spawnError: 0,
      timedOut: 0,
      truncated: 0,
      helperBytes: 0,
      queued: 0,
      // 进过等待队列的命令数
      peakConcurrency: 0
      // 同时占用槽位数的最大值
    };
    function getStats() {
      return { ...stats };
    }
    function isExistingDir(dir) {
      try {
        return require("node:fs").statSync(dir).isDirectory();
      } catch {
        return false;
      }
    }
    function classifySpawnError({ name, cwd, explicitCwd }) {
      if (explicitCwd && !isExistingDir(cwd)) return "helper_cwd_not_found";
      if (name === "pwsh") return "pwsh_spawn_failed";
      if (name === "bash") return "bash_spawn_failed";
      return "cmd_spawn_failed";
    }
    var config = {
      nodeOptions: null,
      pwshOverride: null,
      bashOverride: null,
      gitRegistry: true,
      scriptDir: null,
      systemRoot: "C:\\Windows",
      concurrency: 8
      // 负载没给有效值时的回退
    };
    function configure(c) {
      config = { ...config, ...c };
    }
    function findKey(env, key) {
      const k = key.toUpperCase();
      return Object.keys(env).find((x) => x.toUpperCase() === k);
    }
    function mergeEnv(base, overrides) {
      const out = { ...base };
      for (const [k, v] of Object.entries(overrides || {})) {
        for (; ; ) {
          const old = findKey(out, k);
          if (old === void 0) break;
          delete out[old];
        }
        if (v !== null && v !== void 0) out[k] = String(v);
      }
      return out;
    }
    function childEnv(overrides) {
      const base = { ...process.env };
      if (config.nodeOptions != null && findKey(base, "NODE_OPTIONS") === void 0) {
        base.NODE_OPTIONS = config.nodeOptions;
      }
      return mergeEnv(base, overrides);
    }
    var CMD_MAX_COMMAND_LINE = 8191;
    function prepareCommand(file, args, opts, name = "run") {
      if (typeof file !== "string" || file === "") {
        throw tagError(new TypeError("run: the executable must be a non-empty string"), "helper_invalid_args");
      }
      if (args === void 0 || args === null) args = [];
      if (!Array.isArray(args)) throw tagError(new TypeError("run: args must be an array of strings"), "helper_invalid_args");
      args = args.map(String);
      opts = opts || {};
      const explicitCwd = opts.cwd !== void 0 && opts.cwd !== null;
      const cwd = explicitCwd ? require("node:path").resolve(process.cwd(), String(opts.cwd)) : process.cwd();
      const options = { windowsHide: true, env: childEnv(opts.env), cwd };
      const target = { file, name, cwd, explicitCwd };
      let parsed;
      try {
        parsed = crossSpawn._parse(file, args, options);
      } catch (e) {
        if (e instanceof TypeError && /line breaks/.test(e.message)) {
          throw tagError(
            new TypeError(
              `run: arguments cannot contain CR or LF when the target is a .cmd/.bat script (cmd.exe cannot escape them): ${file}`
            ),
            "cmd_newline_in_args"
          );
        }
        throw tagError(e, classifySpawnError(target));
      }
      if (!parsed.file) {
        const err = new Error(
          `run: cannot start ${file}: ENOENT: not found as an executable on PATH (shell built-ins such as dir or echo are not programs: use pwsh() or bash())`
        );
        err.code = "ENOENT";
        const code = explicitCwd && !isExistingDir(cwd) ? "helper_cwd_not_found" : name === "pwsh" ? "pwsh_spawn_failed" : name === "bash" ? "bash_spawn_failed" : "cmd_not_found_enoent";
        throw tagError(err, code);
      }
      const viaShell = !!parsed.options.windowsVerbatimArguments;
      if (viaShell && !/\.(?:cmd|bat)$/i.test(parsed.file.replace(/[.\s]+$/, ""))) {
        const err = new Error(
          `run: cannot start ${file}: not an executable program (${parsed.file}); only .exe/.com, or .cmd/.bat via cmd.exe, can be started`
        );
        err.code = "ENOEXEC";
        const code = name === "pwsh" ? "pwsh_spawn_failed" : name === "bash" ? "bash_spawn_failed" : "cmd_not_executable_enoexec";
        throw tagError(err, code);
      }
      if (viaShell) {
        const cmdPart = /[\s"]/.test(parsed.command) ? `"${parsed.command}"` : parsed.command;
        const cmdLineLen = cmdPart.length + 1 + parsed.args.join(" ").length;
        if (cmdLineLen > CMD_MAX_COMMAND_LINE) {
          throw tagError(
            new RangeError(
              `run: cmd.exe command line for ${file} is ${cmdLineLen} chars, over the ${CMD_MAX_COMMAND_LINE} limit; shorten arguments, pass inputs via a file, or fall back to native run_command`
            ),
            "helper_invalid_args"
          );
        }
      }
      const command = viaShell ? parsed.command : parsed.file;
      return { ...target, command, args: parsed.args, options: parsed.options };
    }
    function launchPrepared(prepared, stdio) {
      try {
        return require("node:child_process").spawn(prepared.command, prepared.args, { ...prepared.options, stdio });
      } catch (e) {
        throw tagError(e, classifySpawnError(prepared));
      }
    }
    var active = 0;
    var waiting = [];
    var closed = false;
    async function withSlot(name, fn) {
      if (active < config.concurrency) {
        active++;
      } else {
        stats.queued++;
        await new Promise((resolve) => waiting.push(resolve));
      }
      if (closed) return new Promise(() => {
      });
      stats.peakConcurrency = Math.max(stats.peakConcurrency, active);
      stats[name]++;
      try {
        return await fn();
      } finally {
        const next = waiting.shift();
        if (next) next();
        else active--;
      }
    }
    function closeQueue() {
      closed = true;
      waiting.length = 0;
    }
    function rejectUnstarted(name, err) {
      stats[name]++;
      stats.spawnError++;
      return Promise.reject(err);
    }
    var CAPTURE_CAP = 32 * 1024 * 1024;
    var ORPHAN_QUIET_MS = 150;
    var ORPHAN_MAX_MS = 1e3;
    var captureCap = lowered("AGY_PTC_TEST_CAPTURE_CAP_BYTES", CAPTURE_CAP);
    var captureTotal = lowered("AGY_PTC_TEST_CAPTURE_TOTAL_BYTES", 128 * 1024 * 1024);
    var totalKept = 0;
    function lowered(name, max) {
      const n = Number.parseInt(process.env[name], 10);
      return n >= 0 && n < max ? n : max;
    }
    function incompleteUtf8Tail(b) {
      for (let i = 1; i <= Math.min(3, b.length); i++) {
        const x = b[b.length - i];
        if ((x & 192) === 128) continue;
        const need = x >= 240 ? 4 : x >= 224 ? 3 : x >= 192 ? 2 : 1;
        return need > i ? i : 0;
      }
      return 0;
    }
    function decode(buf, truncated) {
      const { isUtf8 } = require("node:buffer");
      const utf8 = truncated ? buf.subarray(0, buf.length - incompleteUtf8Tail(buf)) : buf;
      if (isUtf8(utf8)) return utf8.toString("utf8");
      return new TextDecoder("gb18030").decode(buf, { stream: truncated });
    }
    var MAX_TIMEOUT_MS = 2 ** 31 - 1;
    var TASKKILL_WAIT_MS = 5e3;
    function commandTimeout(opts, name) {
      const t = opts ? opts.timeoutMs : void 0;
      if (t === void 0 || t === null) return null;
      if (typeof t !== "number" || !(t > 0)) {
        throw tagError(new TypeError(`${name}: timeoutMs must be a positive number of milliseconds`), "helper_invalid_args");
      }
      return Math.min(t, MAX_TIMEOUT_MS);
    }
    function killTree(child) {
      require_result().markUnclean();
      const path = require("node:path");
      const { spawn } = require("node:child_process");
      let fallback = () => {
        fallback = () => {
        };
        clearTimeout(guard);
        child.kill();
      };
      const exe = path.join(config.systemRoot, "System32", "taskkill.exe");
      let tk;
      try {
        tk = spawn(exe, ["/T", "/F", "/PID", String(child.pid)], { stdio: "ignore", windowsHide: true });
      } catch {
        child.kill();
        return;
      }
      const guard = setTimeout(() => {
        tk.kill();
        fallback();
      }, TASKKILL_WAIT_MS);
      tk.on("error", () => fallback());
      tk.on("exit", (code) => {
        clearTimeout(guard);
        if (code !== 0) fallback();
      });
    }
    function run(file, args, opts) {
      if (closed) return new Promise(() => {
      });
      let timeoutMs;
      try {
        timeoutMs = commandTimeout(opts, "run");
        if (typeof file !== "string" || file === "") {
          throw tagError(new TypeError("run: the executable must be a non-empty string"), "helper_invalid_args");
        }
        if (args !== void 0 && args !== null && !Array.isArray(args)) {
          throw tagError(new TypeError("run: args must be an array of strings"), "helper_invalid_args");
        }
      } catch (e) {
        return Promise.reject(e);
      }
      let prepared;
      try {
        prepared = prepareCommand(file, args, opts, "run");
      } catch (e) {
        return rejectUnstarted("run", e);
      }
      return withSlot("run", () => collect(prepared, timeoutMs));
    }
    function collect(prepared, timeoutMs) {
      return new Promise((resolve, reject) => {
        let child;
        try {
          child = launchPrepared(prepared, ["ignore", "pipe", "pipe"]);
        } catch (e) {
          stats.spawnError++;
          reject(e);
          return;
        }
        const streams = [
          { chunks: [], cut: false },
          { chunks: [], cut: false }
        ];
        let kept = 0;
        let settled = false;
        let countedTruncated = false;
        let exitedAt = null;
        let exitCode = null;
        let lastData = 0;
        let timer = null;
        let timedOut = false;
        const deadline = timeoutMs === null ? null : setTimeout(() => {
          if (child.exitCode !== null || child.signalCode !== null) return;
          timedOut = true;
          stats.timedOut++;
          killTree(child);
        }, timeoutMs);
        const dueAt = () => Math.min(lastData + ORPHAN_QUIET_MS, exitedAt + ORPHAN_MAX_MS);
        const arm = () => {
          clearTimeout(timer);
          timer = setTimeout(
            () => setImmediate(() => {
              if (Date.now() < dueAt()) return arm();
              child.stdout.destroy();
              child.stderr.destroy();
              done(exitCode);
            }),
            Math.max(0, dueAt() - Date.now())
            // 负数会触发 TimeoutNegativeWarning（E3 起它会出现在输出里）
          );
        };
        const sink = (s) => (b) => {
          lastData = Date.now();
          if (exitedAt !== null) arm();
          if (settled) return;
          stats.helperBytes += b.length;
          const room = Math.min(captureCap - kept, captureTotal - totalKept);
          if (b.length > 0 && b.length > room) {
            s.cut = true;
            if (!countedTruncated) {
              countedTruncated = true;
              stats.truncated++;
            }
            b = b.subarray(0, Math.max(room, 0));
          }
          if (b.length) s.chunks.push(b);
          kept += b.length;
          totalKept += b.length;
        };
        const release = () => {
          settled = true;
          totalKept -= kept;
        };
        child.stdout.on("data", sink(streams[0]));
        child.stderr.on("data", sink(streams[1]));
        const text = (s) => decode(Buffer.concat(s.chunks), s.cut);
        const done = (code) => {
          clearTimeout(timer);
          if (settled) return;
          release();
          if (!timedOut && code !== null && code !== 0) stats.nonZero++;
          resolve({
            code: timedOut ? null : code,
            stdout: text(streams[0]),
            stderr: text(streams[1]),
            timedOut,
            truncated: streams[0].cut || streams[1].cut
          });
        };
        child.on("error", (e) => {
          clearTimeout(timer);
          clearTimeout(deadline);
          if (settled) return;
          release();
          stats.spawnError++;
          const { name, file } = prepared;
          reject(tagError(new Error(`${name}: cannot start ${file}: ${e.message}`), classifySpawnError(prepared)));
        });
        child.on("exit", (code) => {
          clearTimeout(deadline);
          exitCode = code;
          exitedAt = Date.now();
          lastData = Math.max(lastData, exitedAt);
          arm();
        });
        child.on("close", done);
      });
    }
    var PWSH_PREAMBLE = "try { [Console]::InputEncoding = [Console]::OutputEncoding = $OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch {}; ";
    var PWSH_MAX_COMMAND_LINE = 32766;
    var PWSH_FLAGS = ["-NoLogo", "-NoProfile", "-NonInteractive", "-OutputFormat", "Text", "-EncodedCommand"];
    function pathDirs() {
      const env = process.env;
      return (env[findKey(env, "PATH")] || "").split(";").map((d) => d.replace(/"/g, "").trim());
    }
    function locatePwsh() {
      const fs = require("node:fs");
      const path = require("node:path");
      if (config.pwshOverride) {
        if (fs.existsSync(config.pwshOverride)) return config.pwshOverride;
        throw tagError(
          new Error(
            `pwsh: PowerShell 7 not found: AGY_PTC_PWSH points to a missing file: ${config.pwshOverride} (install PowerShell 7 or fix AGY_PTC_PWSH)`
          ),
          "pwsh_not_found"
        );
      }
      const dirs = pathDirs();
      if (process.env.ProgramFiles) dirs.push(path.join(process.env.ProgramFiles, "PowerShell", "7"));
      for (const d of dirs) {
        if (!d || !path.isAbsolute(d)) continue;
        const p = path.join(d, "pwsh.exe");
        if (fs.existsSync(p)) return p;
      }
      throw tagError(
        new Error("pwsh: PowerShell 7 (pwsh.exe) not found on PATH (install PowerShell 7 or set AGY_PTC_PWSH)"),
        "pwsh_not_found"
      );
    }
    function pwsh(script, opts) {
      if (closed) return new Promise(() => {
      });
      if (typeof script !== "string") {
        return Promise.reject(tagError(new TypeError("pwsh: script must be a string"), "helper_invalid_args"));
      }
      let exe;
      try {
        exe = locatePwsh();
      } catch (e) {
        return rejectUnstarted("pwsh", e);
      }
      const encoded = Buffer.from(PWSH_PREAMBLE + script, "utf16le").toString("base64");
      const argv = [exe, ...PWSH_FLAGS, encoded];
      const length = argv.reduce((n, a) => n + a.length + (/[\s"]/.test(a) ? 2 : 0), argv.length - 1);
      if (length > PWSH_MAX_COMMAND_LINE) {
        return rejectUnstarted(
          "pwsh",
          tagError(
            new RangeError(
              `pwsh: script too long: the encoded command line is ${length} UTF-16 chars, over the ${PWSH_MAX_COMMAND_LINE} limit (about 11,500 script chars); write this logic in JavaScript instead, calling run() for individual commands`
            ),
            "pwsh_script_too_long"
          )
        );
      }
      let timeoutMs;
      try {
        timeoutMs = commandTimeout(opts, "pwsh");
      } catch (e) {
        return Promise.reject(e);
      }
      let prepared;
      try {
        prepared = prepareCommand(exe, argv.slice(1), opts, "pwsh");
      } catch (e) {
        return rejectUnstarted("pwsh", e);
      }
      return withSlot("pwsh", () => collect(prepared, timeoutMs));
    }
    var BASH_FLAGS = ["--noprofile", "--norc"];
    var BASH_NOT_FOUND = "bash: Git Bash not found: searched git.exe on PATH, the GitForWindows registry key and common install paths (install Git for Windows or set AGY_PTC_BASH); System32\\bash.exe (WSL) is never used";
    var bashSeq = 0;
    function isSystemDir(p) {
      const path = require("node:path");
      return /\\(system32|syswow64|sysnative|sysarm32)\\/i.test(path.resolve(p));
    }
    function gitRootBash(root) {
      const fs = require("node:fs");
      const path = require("node:path");
      const exe = path.join(root, "bin", "bash.exe");
      if (fs.existsSync(exe) && fs.existsSync(path.join(root, "git-bash.exe")) && !isSystemDir(exe)) return exe;
      return null;
    }
    var registryRoots = null;
    function registryGitRoots() {
      if (registryRoots) return registryRoots;
      const path = require("node:path");
      const { spawnSync } = require("node:child_process");
      const reg = path.join(config.systemRoot, "System32", "reg.exe");
      const roots = [];
      for (const key of ["HKLM\\SOFTWARE\\GitForWindows", "HKCU\\SOFTWARE\\GitForWindows"]) {
        const r = spawnSync(reg, ["query", key, "/v", "InstallPath"], { encoding: "utf8", windowsHide: true });
        const m = r.status === 0 && /^\s*InstallPath\s+REG_(?:EXPAND_)?SZ\s+(.+?)\s*$/im.exec(r.stdout || "");
        if (m) roots.push(m[1]);
      }
      registryRoots = roots;
      return roots;
    }
    function locateBash() {
      const fs = require("node:fs");
      const path = require("node:path");
      if (config.bashOverride) {
        if (isSystemDir(config.bashOverride)) {
          throw tagError(
            new Error(
              `bash: AGY_PTC_BASH points into the Windows system directory (the WSL entry, not Git Bash): ${config.bashOverride}`
            ),
            "bash_system_dir"
          );
        }
        if (fs.existsSync(config.bashOverride)) return config.bashOverride;
        throw tagError(
          new Error(
            `bash: Git Bash not found: AGY_PTC_BASH points to a missing file: ${config.bashOverride} (install Git for Windows or fix AGY_PTC_BASH)`
          ),
          "bash_not_found"
        );
      }
      const env = process.env;
      for (const d of pathDirs()) {
        if (!d || !path.isAbsolute(d) || !fs.existsSync(path.join(d, "git.exe"))) continue;
        for (let cur = path.resolve(d); ; ) {
          const exe = gitRootBash(cur);
          if (exe) return exe;
          const up = path.dirname(cur);
          if (up === cur) break;
          cur = up;
        }
      }
      const roots = config.gitRegistry ? [...registryGitRoots()] : [];
      for (const k of ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]) {
        if (env[k]) roots.push(path.join(env[k], "Git"));
      }
      if (env.LOCALAPPDATA) roots.push(path.join(env.LOCALAPPDATA, "Programs", "Git"));
      for (const r of roots) {
        const exe = gitRootBash(r);
        if (exe) return exe;
      }
      throw tagError(new Error(BASH_NOT_FOUND), "bash_not_found");
    }
    function bash(script, opts) {
      if (closed) return new Promise(() => {
      });
      if (typeof script !== "string") {
        return Promise.reject(tagError(new TypeError("bash: script must be a string"), "helper_invalid_args"));
      }
      const fs = require("node:fs");
      const path = require("node:path");
      const crypto = require("node:crypto");
      let exe;
      try {
        exe = locateBash();
      } catch (e) {
        return rejectUnstarted("bash", e);
      }
      let timeoutMs;
      try {
        timeoutMs = commandTimeout(opts, "bash");
      } catch (e) {
        return Promise.reject(e);
      }
      let file;
      let prepared;
      try {
        file = path.join(config.scriptDir, `${process.pid}-${++bashSeq}-${crypto.randomBytes(16).toString("hex")}.sh`);
        const bashOpts = { ...opts, env: { ...opts && opts.env, BASH_ENV: null } };
        prepared = prepareCommand(exe, [...BASH_FLAGS, file], bashOpts, "bash");
      } catch (e) {
        return rejectUnstarted("bash", e);
      }
      return withSlot("bash", async () => {
        try {
          try {
            fs.mkdirSync(config.scriptDir, { recursive: true });
            fs.writeFileSync(file, script.replace(/\r\n?/g, "\n"), { flag: "wx" });
          } catch (e) {
            stats.spawnError++;
            throw tagError(e, "bash_script_io_error");
          }
          return await collect(prepared, timeoutMs);
        } finally {
          try {
            fs.unlinkSync(file);
          } catch {
          }
        }
      });
    }
    module2.exports = {
      configure,
      run,
      pwsh,
      bash,
      prepareCommand,
      launchPrepared,
      closeQueue,
      classifySpawnError,
      getStats
    };
  }
});

// src/stash.cjs
var require_stash = __commonJS({
  "src/stash.cjs"(exports2, module2) {
    "use strict";
    var fs = require("node:fs");
    var path = require("node:path");
    var { tagError, getErrorCode: getErrorCode2 } = require_errors();
    var KEY_RE = /^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$/;
    var LOCK_WAIT_MS = 5e3;
    var LOCK_SETUP_MS = 500;
    var LEFTOVER_AGE_MS = 3e5;
    var RENAME_RETRIES = 5;
    var LOCK_LOST = /* @__PURE__ */ new Set(["ENOENT", "EEXIST", "EPERM", "EACCES", "EBUSY"]);
    var TRANSIENT = /* @__PURE__ */ new Set(["EACCES", "EPERM", "EBUSY"]);
    var config = { dir: null, keyCap: 0, dirCap: 0, maxKeys: 0 };
    var seq = 0;
    var stats = { writes: 0, reads: 0, hits: 0, deletes: 0 };
    function configure(c) {
      config = c;
    }
    function getStats() {
      return Object.values(stats).some((n) => n > 0) ? { ...stats } : void 0;
    }
    function sleep(ms) {
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
    }
    function uniqueName(prefix) {
      const rand = require("node:crypto").randomBytes(4).toString("hex");
      return path.join(config.dir, `${prefix}-${process.pid}-${++seq}-${rand}`);
    }
    function checkCall(key, name) {
      if (typeof key !== "string" || !KEY_RE.test(key)) {
        throw tagError(
          new TypeError(`${name}: key must be 1-64 characters from A-Z a-z 0-9 . _ - and must not start with "."`),
          "stash_invalid_key"
        );
      }
      if (config.dir === null) throw ioError(name);
    }
    function targetOf(key) {
      return path.join(config.dir, `k-${Buffer.from(key, "utf8").toString("hex")}.json`);
    }
    function quotaError(name, what) {
      return tagError(
        new RangeError(`${name}: stash quota exceeded: ${what}; store less, or delete keys with store(key, undefined)`),
        "stash_quota_exceeded"
      );
    }
    function ioError(name) {
      return tagError(
        new Error(`${name}: the stash directory is not accessible; regenerate the intermediate result without it`),
        "stash_io_error"
      );
    }
    function guardIo(name, fn) {
      try {
        return fn();
      } catch (e) {
        throw getErrorCode2(e) ? e : ioError(name);
      }
    }
    function dirExists() {
      try {
        fs.statSync(config.dir);
        return true;
      } catch (e) {
        if (e.code === "ENOENT") return false;
        throw e;
      }
    }
    function withLock(fn) {
      const fd = acquireLock();
      try {
        fs.writeSync(fd, String(process.pid));
        return fn();
      } finally {
        try {
          fs.closeSync(fd);
        } catch {
        }
      }
    }
    function acquireLock() {
      const lockDir = path.join(config.dir, ".dir.lock");
      const owner = path.join(lockDir, "owner");
      const deadline = performance.now() + LOCK_WAIT_MS;
      for (; ; ) {
        const fd = tryLock(lockDir, owner);
        if (fd !== null) return fd;
        const reclaimed = tryReclaim(lockDir, owner);
        if (performance.now() >= deadline) throw new Error("stash lock timeout");
        if (!reclaimed) sleep(2 + Math.random() * 18);
      }
    }
    function tryLock(lockDir, owner) {
      try {
        fs.mkdirSync(lockDir);
      } catch (e) {
        if (e.code === "EEXIST") return null;
        throw e;
      }
      try {
        return fs.openSync(owner, "wx");
      } catch (e) {
        if (LOCK_LOST.has(e.code)) return null;
        throw e;
      }
    }
    function tryReclaim(lockDir, owner) {
      const stale = uniqueName(".stale");
      try {
        if (!fs.existsSync(owner) && Date.now() - fs.statSync(lockDir).mtimeMs <= LOCK_SETUP_MS) return false;
        fs.renameSync(lockDir, stale);
      } catch (e) {
        if (LOCK_LOST.has(e.code)) return false;
        throw e;
      }
      removeQuietly(stale);
      return true;
    }
    function removeQuietly(p) {
      try {
        fs.rmSync(p, { recursive: true, force: true });
      } catch {
      }
    }
    function sweepLeftovers(names) {
      const cutoff = Date.now() - LEFTOVER_AGE_MS;
      for (const n of names) {
        if (!n.startsWith(".t-") && !n.startsWith(".stale-")) continue;
        const p = path.join(config.dir, n);
        try {
          if (fs.statSync(p).mtimeMs < cutoff) removeQuietly(p);
        } catch {
        }
      }
    }
    function serialize(value) {
      let json;
      try {
        json = JSON.stringify(value);
      } catch {
      }
      if (json === void 0) {
        throw tagError(
          new TypeError(
            "store: value is not JSON-serializable (function, symbol, BigInt, circular reference or a throwing toJSON)"
          ),
          "stash_not_serializable"
        );
      }
      const buf = json.length > config.keyCap ? null : Buffer.from(json, "utf8");
      if (!buf || buf.length > config.keyCap) {
        throw quotaError("store", `the value is over the per-key limit of ${config.keyCap} bytes of JSON`);
      }
      return buf;
    }
    function checkQuota(names, target, size) {
      let total = size;
      let keys = 1;
      for (const n of names) {
        if (!/^k-[0-9a-f]+\.json$/.test(n)) continue;
        const p = path.join(config.dir, n);
        if (p === target) continue;
        keys++;
        total += fs.statSync(p).size;
      }
      if (total > config.dirCap) throw quotaError("store", `all keys together would be over ${config.dirCap} bytes`);
      if (keys > config.maxKeys && !names.includes(path.basename(target))) {
        throw quotaError("store", `there would be more than ${config.maxKeys} keys`);
      }
    }
    function replaceFile(target, buf) {
      const tmp = uniqueName(".t");
      try {
        fs.writeFileSync(tmp, buf, { flag: "wx" });
        for (let i = 1; ; i++) {
          try {
            fs.renameSync(tmp, target);
            return;
          } catch (e) {
            if (i > RENAME_RETRIES || !TRANSIENT.has(e.code)) throw e;
            sleep(10 * i);
          }
        }
      } catch (e) {
        removeQuietly(tmp);
        throw e;
      }
    }
    function store(key, value) {
      checkCall(key, "store");
      if (value === void 0) {
        guardIo("store", () => {
          if (dirExists()) withLock(() => removeKey(targetOf(key)));
        });
        stats.deletes++;
        return;
      }
      const buf = serialize(value);
      guardIo("store", () => {
        fs.mkdirSync(config.dir, { recursive: true });
        withLock(() => {
          const names = fs.readdirSync(config.dir);
          sweepLeftovers(names);
          const target = targetOf(key);
          checkQuota(names, target, buf.length);
          replaceFile(target, buf);
        });
      });
      stats.writes++;
    }
    function removeKey(target) {
      try {
        fs.unlinkSync(target);
      } catch (e) {
        if (e.code !== "ENOENT") throw e;
      }
      sweepLeftovers(fs.readdirSync(config.dir));
    }
    function load(key) {
      checkCall(key, "load");
      const buf = guardIo("load", () => dirExists() ? withLock(() => readKey(targetOf(key))) : null);
      let value;
      if (buf !== null) {
        try {
          value = JSON.parse(buf.toString("utf8"));
        } catch {
          throw tagError(
            new Error("load: the stored value is corrupt; regenerate the intermediate result and store() it again"),
            "stash_corrupt"
          );
        }
        stats.hits++;
      }
      stats.reads++;
      return value;
    }
    function readKey(target) {
      let fd;
      try {
        fd = fs.openSync(target, "r");
      } catch (e) {
        if (e.code === "ENOENT") return null;
        throw e;
      }
      try {
        const st = fs.fstatSync(fd);
        if (!st.isFile()) throw new Error("stash entry is not a file");
        if (st.size > config.keyCap) {
          throw quotaError("load", `the stored value is over the per-key limit of ${config.keyCap} bytes`);
        }
        const buf = Buffer.alloc(st.size);
        let n = 0;
        while (n < buf.length) {
          const got = fs.readSync(fd, buf, n, buf.length - n, null);
          if (got === 0) break;
          n += got;
        }
        return buf.subarray(0, n);
      } finally {
        fs.closeSync(fd);
      }
    }
    module2.exports = { configure, store, load, getStats };
  }
});

// src/globals.cjs
var require_globals = __commonJS({
  "src/globals.cjs"(exports2, module2) {
    "use strict";
    var path = require("node:path");
    var { createRequire } = require("node:module");
    function installGlobals2(helper2, stash2) {
      globalThis.run = helper2.run;
      globalThis.pwsh = helper2.pwsh;
      globalThis.bash = helper2.bash;
      globalThis.store = stash2.store;
      globalThis.load = stash2.load;
      globalThis.require = createRequire(path.join(process.cwd(), "__agy_ptc_program__.js"));
    }
    module2.exports = { installGlobals: installGlobals2 };
  }
});

// src/argv.cjs
var require_argv = __commonJS({
  "src/argv.cjs"(exports2, module2) {
    "use strict";
    var { getErrorCode: getErrorCode2 } = require_errors();
    function runArgv2(argv, helper2, result2) {
      const [file, ...args] = argv;
      let prepared;
      let child;
      try {
        prepared = helper2.prepareCommand(file, args, {}, "run");
        child = helper2.launchPrepared(prepared, ["ignore", 1, 1]);
      } catch (e) {
        result2.fail(e, getErrorCode2(e) ?? "cmd_spawn_failed");
        return;
      }
      let settled = false;
      child.on("error", (e) => {
        if (settled) return;
        settled = true;
        result2.fail(new Error(`run: cannot start ${file}: ${e.message}`), helper2.classifySpawnError(prepared));
      });
      child.on("exit", (code) => {
        if (settled) return;
        settled = true;
        result2.exited(code ?? 1);
      });
    }
    module2.exports = { runArgv: runArgv2 };
  }
});

// src/bootstrap.cjs
var { readPayload } = require_payload();
var { installConsole } = require_console();
var { warmupDynamicImport, runProgram, isCompileSyntaxError } = require_program();
var result = require_result();
var { getErrorCode } = require_errors();
var helper = require_helper();
var stash = require_stash();
var { installGlobals } = require_globals();
var { runArgv } = require_argv();
var payload = readPayload();
result.init(payload);
function bootstrap() {
  try {
    installConsole();
    const limit = payload.helperConcurrency;
    helper.configure({
      nodeOptions: payload.nodeOptions ?? null,
      pwshOverride: process.env.AGY_PTC_PWSH || null,
      bashOverride: process.env.AGY_PTC_BASH || null,
      gitRegistry: !process.env.AGY_PTC_TEST_NO_GIT_REGISTRY,
      scriptDir: payload.scriptDir ?? null,
      // taskkill.exe 所在的系统目录同样在程序运行前取一次
      systemRoot: process.env.SystemRoot || "C:\\Windows",
      ...Number.isInteger(limit) && limit > 0 && { concurrency: limit }
    });
    process.on("uncaughtException", (err) => result.fail(err, getErrorCode(err) ?? "unattributed_uncaught"));
    process.on(
      "unhandledRejection",
      (reason) => result.fail(reason, getErrorCode(reason) ?? "unattributed_uncaught")
    );
  } catch (err) {
    result.fail(err, "runtime_internal_error");
    return;
  }
  if (payload.kind === "code") {
    runCode(payload.code);
  } else if (payload.kind === "argv") {
    runArgv(payload.argv, helper, result);
  } else {
    result.fail(new Error(`unsupported payload kind: ${payload.kind}`), "unsupported_payload_kind");
  }
}
function runCode(code) {
  try {
    result.setStatsProvider(helper.getStats);
    result.setCommitHook(helper.closeQueue);
    stash.configure({
      dir: payload.stashDir ?? null,
      keyCap: payload.stashKeyCap,
      dirCap: payload.stashDirCap,
      maxKeys: payload.stashMaxKeys
    });
    result.setStashProvider(stash.getStats);
    installGlobals(helper, stash);
    let explicitExit = false;
    const originalExit = process.exit;
    process.exit = function exit(...args) {
      explicitExit = true;
      try {
        return originalExit.apply(process, args);
      } catch (e) {
        explicitExit = false;
        throw e;
      }
    };
    process.on("exit", (code2) => {
      if (explicitExit) result.exited(code2);
    });
    try {
      if (typeof Error.stackTraceLimit === "number" && Error.stackTraceLimit < 32) {
        Error.stackTraceLimit = 32;
      }
    } catch {
    }
    process.on("beforeExit", () => result.unfinished());
  } catch (err) {
    result.fail(err, "runtime_internal_error");
    return;
  }
  warmupDynamicImport().then(
    () => runProgram(code).then(
      (value) => setImmediate(() => result.complete(value)),
      (err) => result.fail(
        err,
        isCompileSyntaxError(err) ? "js_syntax_error" : getErrorCode(err) ?? "user_runtime_error"
      )
    ),
    (err) => result.fail(err, "runtime_internal_error")
  );
}
bootstrap();

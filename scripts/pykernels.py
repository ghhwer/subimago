"""Synthetic CPython workloads, run unchanged on the host and in the guest (scripts/bench.mjs --kernels).

    python pykernels.py            time every kernel in this process, print milliseconds
    python pykernels.py NAME [N]   run one kernel N times (what bench.mjs does inside the guest)
"""
import sys, time, json, re, hashlib


def int_loop():
    x = 0
    for i in range(300000):
        x += i & 7
    return x


def float_loop():
    x = 0.0
    for i in range(200000):
        x += i * 0.5 + 1.0
    return x


def calls():
    def fib(n):
        return n if n < 2 else fib(n - 1) + fib(n - 2)
    return fib(22)


def listcomp():
    return sum([i * i for i in range(200000) if i % 3])


def dict_ops():
    d = {}
    for i in range(60000):
        d[str(i)] = i
    return sum(d[k] for k in d)


def strings():
    s = "".join(str(i) for i in range(40000))
    return len(s.replace("1", "one").split("0"))


def sort():
    a = [(i * 7919) % 100003 for i in range(60000)]
    a.sort()
    return sorted(a, reverse=True)[0]


def classes():
    class P:
        def __init__(self, x): self.x = x
        def inc(self): self.x += 1
    p = P(0)
    for _ in range(100000):
        p.inc()
    return p.x


def json_rt():
    d = [{"a": i, "b": str(i)} for i in range(300)]
    for _ in range(40):
        json.loads(json.dumps(d))


def regex():
    t = "foo=1; bar=22; baz=333; " * 2000
    return len(re.findall(r"(\w+)=(\d+)", t))


def sha256():  # C code in libpython, the part that is not interpreter work
    return hashlib.sha256(b"x" * (4 << 20)).hexdigest()


def bigint():
    x = 3 ** 30000
    return (x * x).bit_length()


KERNELS = {f.__name__: f for f in (int_loop, float_loop, calls, listcomp, dict_ops, strings, sort, classes, json_rt, regex, sha256, bigint)}

if __name__ == "__main__":
    if len(sys.argv) > 1:
        if sys.argv[1] in KERNELS:
            for _ in range(int(sys.argv[2]) if len(sys.argv) > 2 else 1):
                KERNELS[sys.argv[1]]()
    else:
        print(sys.version.split()[0])
        for name, f in KERNELS.items():
            f()  # warm
            t = time.perf_counter(); f(); print(f"{name} {(time.perf_counter() - t) * 1000:.1f}")

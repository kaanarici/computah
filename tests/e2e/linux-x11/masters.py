"""Names of every X input device, one per line."""
import ctypes as c
class Info(c.Structure):
    _fields_ = [("id", c.c_int), ("name", c.c_char_p), ("use", c.c_int), ("attachment", c.c_int), ("enabled", c.c_int), ("n", c.c_int), ("classes", c.c_void_p)]
x, xi = c.CDLL("libX11.so.6"), c.CDLL("libXi.so.6")
x.XOpenDisplay.restype = c.c_void_p; xi.XIQueryDevice.restype = c.POINTER(Info); xi.XIQueryDevice.argtypes = [c.c_void_p, c.c_int, c.POINTER(c.c_int)]
xi.XIQueryVersion.argtypes = [c.c_void_p, c.POINTER(c.c_int), c.POINTER(c.c_int)]
d, n, a, b = x.XOpenDisplay(None), c.c_int(), c.c_int(2), c.c_int(0)
xi.XIQueryVersion(d, a, b)
for i in (lambda l: [l[k] for k in range(n.value)])(xi.XIQueryDevice(d, 0, n)): print(i.use, i.name.decode())

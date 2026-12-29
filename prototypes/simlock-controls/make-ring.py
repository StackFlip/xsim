"""Synthetic display, matching the padded row stride of the trial iPhone 17e."""
from pathlib import Path
import struct
w,h,stride,capacity=1170,2532,4864,12316672
size=h*stride
with Path("mock.ring").open("wb") as f:
    f.write(struct.pack("<IIIIQQIIIIIQI",0x52465358,1,64,3,capacity,1,0,w,h,stride,0x42475241,size,0))
    f.write((b"\xbb\xaa\x99\xff"*w+bytes(stride-w*4))*h)
    f.truncate(64+capacity*3)

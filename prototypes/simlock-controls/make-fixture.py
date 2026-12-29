import av, re, struct
from pathlib import Path
from fractions import Fraction
from PIL import Image
c=av.CodecContext.create("libx264","w")
c.width,c.height=1206,2622
c.pix_fmt="yuv420p"
c.time_base=Fraction(1,30)
c.options={"preset":"ultrafast","tune":"zerolatency","x264-params":"repeat-headers=1:annexb=1"}
f=av.VideoFrame.from_image(Image.new("RGB",(c.width,c.height),"#badaef"))
nals=re.split(b"\x00\x00\x00?\x01",bytes(c.encode(f)[0]))
Path("unit.avcc").write_bytes(b"".join(struct.pack(">I",len(n))+n for n in nals if n))

"""Synthetic frames only. The simulator isn't involved."""
import io, struct
import av
from PIL import Image
from filter import Codec, render, packet, relay

size = 780,1688
src = av.VideoFrame.from_image(Image.new("RGB",size,"#adc2de"))
wire = Codec().encode(src)
head = b'HTTP/1.1 200 OK\r\n\r\n'
data = head + packet(4,bytes([1,0])) + wire + packet(4,bytes([0,0])) + packet(4,bytes([1,1])) + packet(0,b'')
out = io.BytesIO()
relay(io.BytesIO(data),out)
out.seek(0)
assert out.read(len(head)) == head
frames=[]
while chunk:=out.read(4):
    n=struct.unpack(">I",chunk)[0]
    tag, payload=out.read(1)[0], out.read(n-1)
    if tag == 1:
        dec = av.CodecContext.create("h264","r")
        dec.extradata = payload
        dec.thread_count=1
    elif tag in (2,3):
        frames.extend(f.to_image() for f in dec.decode(av.Packet(payload)))
    else:
        assert tag==0
assert len(frames)==3
for i,frame in enumerate(frames):
    assert frame.size==size
    frame.thumbnail((390,844))
    frame.save(f"fixture-{i}.png")
assert frames[0].getpixel((170,414))[0] < 130
assert frames[1].getpixel((170,414))[0] > 150
assert frames[1].getpixel((366,411))[0] < 130
assert src.to_image().getpixel((340,828))[0] > 150
print("Clean source, AVCC round trip, idle expand/collapse and rotate passed")

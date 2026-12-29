from tile import panel
from viewer import Codec, packet, relay
import av,io,struct
from PIL import Image
size = 780,1688
src = av.VideoFrame.from_image(Image.new("RGB",size,"#eef0f4"))
wire = Codec().encode(src)
head = b'HTTP/1.1 200 OK\r\n\r\n'
def state(opened,turn,drag,x,y):
    return packet(4,struct.pack(">BBBdd",opened,turn,drag,x,y))
start=state(0,0,0,254/360,23/780)
data = head + start + wire + state(0,0,1,.5,.5) + state(0,0,0,21/360,.5) + state(1,1,0,.05,.5) + packet(0,b'')
out=io.BytesIO()
relay(io.BytesIO(data),out)
out.seek(0)
assert out.read(len(head))==head
frames=[]
while chunk:=out.read(4):
    n=struct.unpack(">I",chunk)[0]
    tag, payload=out.read(1)[0], out.read(n-1)
    if tag == 1:
        dec = av.CodecContext.create("h264","r")
        dec.extradata=payload
        dec.thread_count=1
    elif tag in (2,3):
        frames.extend(f.to_image() for f in dec.decode(av.Packet(payload)))
    else: assert tag==0
assert len(frames)==4
for i,frame in enumerate(frames):
    assert frame.size==size
    frame.thumbnail((390,844))
    frame.save(f"drag-{i}.png")
for i,(x,y) in enumerate([(275,25),(195,422),(23,422)]):
    assert min(frames[i].crop((x-7,y-7,x+7,y+7)).getextrema()[0])<175
    if i!=1: assert frames[i].getpixel((195,422))[0]>210
assert src.to_image().getpixel((550,50))[0]>210
print("Idle video updated on drag and dock. Clean source and AVCC round trip passed.")

"""Isolated synthetic sample. No phone, real sessions, or screen captures involved."""
import subprocess,sys,struct,time,statistics,io
from viewer import Codec,packet
from PIL import Image, ImageDraw, ImageFont
import av
w,h=1170,2532
canvas=Image.new("RGB",(w,h+2688),"#eef1f5")
f=ImageFont.truetype('/usr/share/fonts/truetype/lato/Lato-Bold.ttf',43)
d=ImageDraw.Draw(canvas)
for i,y in enumerate(range(0,canvas.height,168)):
    d.rounded_rectangle((42,y+5,w-42,y+162),radius=36,fill="white")
    d.rounded_rectangle((72,y+32,176,y+136),radius=26,fill=('#118acb','#ff872b','#41c76b','#9158bd')[i%4])
    d.text((202,y+55),f'Example list item number {i+1}',fill="#151516",font=f)
    d.text((w-110,y+50),'›',fill="#a0a0a0",font=f)
src=Codec()
data=[]
for i in range(110):
    off=i*22
    data.append(src.encode(av.VideoFrame.from_image(canvas.crop((0,off,w,h+off)))))
head = b'HTTP/1.1 200 OK\r\n\r\n'
def read_picture(pipe):
    while True:
        n,tag=struct.unpack(">IB",pipe.read(5))
        body=pipe.read(n-1)
        if tag in (2,3):return len(body)
def timed_run(opened):
    with subprocess.Popen([sys.executable,"viewer.py"],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL) as proc:
        proc.stdin.write(head+packet(4,struct.pack(">BBBdd",opened,0,0,254/360,23/780)))
        proc.stdin.flush()
        assert proc.stdout.read(len(head))==head
        times=[]
        for chunk in data:
            start=time.perf_counter()
            proc.stdin.write(chunk)
            proc.stdin.flush()
            read_picture(proc.stdout)
            times.append((time.perf_counter()-start)*1000)
        proc.stdin.close()
        assert proc.wait(timeout=5)==0
        return times[10:]
for name,opened in [('button',0),('menu',1)]:
    ts=timed_run(opened)
    print(name, 'n',len(ts),'median ms',round(statistics.median(ts),2),'p95 ms',round(statistics.quantiles(ts,n=100)[94],2))

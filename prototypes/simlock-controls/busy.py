"""Synthetic scrolling fixture with identical dimensions and stride to the example."""
from pathlib import Path
import struct
from PIL import Image, ImageDraw, ImageFont
w,h,stride,cap=1170,2532,4864,12316672
im=Image.new('RGB',(stride//4,h+192),'#eef1f5')
d=ImageDraw.Draw(im)
f=ImageFont.truetype('/usr/share/fonts/truetype/lato/Lato-Bold.ttf',43)
for i,y in enumerate(range(0,h+192,177)):
    d.rounded_rectangle((42,y+5,w-42,y+168),radius=36,fill='white')
    d.rounded_rectangle((72,y+32,176,y+136),radius=26,fill=('#118acb','#ff872b','#41c76b','#9158bd')[i%4])
    d.text((202,y+55),f'Example list item number {i+1}',fill='#151516',font=f)
with Path("moving.ring").open("wb") as out:
    out.write(struct.pack("<IIIIQQIIIIIQI",0x52465358,1,64,3,cap,1,0,w,h,stride,0x42475241,stride*h,0))
    for i in range(3):
        out.seek(64+cap*i)
        out.write(im.crop((0,i*36,stride//4,h+i*36)).convert("RGBA").tobytes('raw','BGRA'))
    out.truncate(64+3*cap)

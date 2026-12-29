"""Throwaway in-stream UI. Geometry is in short-edge units, matching controls.rs."""
from functools import lru_cache
from PIL import Image, ImageDraw, ImageFont

@lru_cache(maxsize=8)
def artwork(w,h,expanded,turn,drag):
    scale=min(w,h)/360
    side=312 if expanded else (22 if drag else 15)
    s=4
    im=Image.new("RGBA",(side*s,side*s))
    d=ImageDraw.Draw(im)
    ink="#f4f6fb"
    accent="#95caff"
    def coords(*args): return tuple(round(v*s) for v in args)
    def box(a,b,c,e,r,color,edge=None,line=1):
        d.rounded_rectangle(coords(a,b,c,e),radius=r*s,fill=color,outline=edge,width=round(line*s))
    def line(*args,color=ink,thick=2):
        d.line(coords(*args),fill=color,width=round(thick*s),joint="curve")
    def label(x,y,text,size=12,color=ink):
        font=ImageFont.truetype('/usr/share/fonts/truetype/lato/Lato-Bold.ttf',size*s)
        d.text(coords(x,y),text,anchor="mm",font=font,fill=color)
    def grid(x,y,n):
        for dx in (-1,1):
            for dy in (-1,1):
                a=x+dx*n*.66
                b=y+dy*n*.66
                box(a-n/2,b-n/2,a+n/2,b+n/2,n*.25,accent if dx==dy==-1 else ink)
    if not expanded:
        box(.25,.25,side-.25,side-.25,side*.34,(22,25,34,215 if drag else 144),(255,255,255,112),.5)
        grid(side/2,side/2,side*.22)
    else:
        box(.5,.5,311.5,311.5,30,(21,24,32,248),"#696e79",.8)
        grid(26,23,6)
        label(60,22,"xsim",15)
        label(117,23,"Controls",14,"#bac2d2")
        box(263,9,292,38,15,"#353a46")
        line(273,19,282,28)
        line(282,19,273,28)
        for i,name in enumerate(["Rotate left","Portrait","Rotate right","Switcher","Home","Lock","Volume −","Keyboard","Volume +"]):
            x,y=60+96*(i%3),88+84*(i//3)
            box(x-45,y-39,x+45,y+39,17,"#263f5b" if i==4 else "#303440")
            label(x,y+18,name)
            y-=10
            if i==1:
                box(x-8,y-14,x+8,y+14,4,None,ink,2)
                line(x-3,y+10,x+3,y+10,thick=1.5)
            if i in (0,2):
                sign=-1 if i==0 else 1
                box(x-13,y-3,x+13,y+13,4,None,ink,2)
                line(x+sign*9,y+2,x+sign*9,y+8,thick=1.5)
                line(x-sign*8,y-6,x-sign*8,y-8,x-sign*6,y-11,x+sign*7,y-11,color=accent)
                line(x+sign*4,y-15,x+sign*8,y-11,x+sign*4,y-7,color=accent)
            if i==3:
                box(x-14,y-9,x+2,y+11,4,None,ink,2)
                box(x-6,y-13,x+13,y+11,4,"#303440",ink,2)
            if i==4:
                line(x-14,y,x,y-13,x+14,y,x+10,y,x+10,y+11,x+3,y+11,x+3,y+3,x-3,y+3,x-3,y+11,x-10,y+11,x-10,y,x-14,y,color=accent,thick=2.3)
            if i==5:
                box(x-7,y-14,x+7,y+6,7,None,ink,2)
                box(x-10,y-3,x+10,y+13,4,"#303440",ink,2)
                line(x,y+3,x,y+7)
            if i in (6,8):
                line(x-14,y-5,x-9,y-5,x-2,y-11,x-2,y+11,x-9,y+5,x-14,y+5,x-14,y-5)
                line(x+3,y,x+14,y,color=accent)
                if i==8: line(x+8.5,y-5.5,x+8.5,y+5.5,color=accent)
            if i==7:
                box(x-15,y-10,x+15,y+10,4,None,ink,2)
                for a in range(-10,11,5):
                    for b in (-5,0): line(x+a-1,y+b,x+a+1,y+b)
                line(x-7,y+5,x+7,y+5)
    k=round(side*scale)
    im=im.resize((k,k),Image.Resampling.LANCZOS)
    if turn: im=im.transpose([None,Image.Transpose.ROTATE_90,Image.Transpose.ROTATE_180,Image.Transpose.ROTATE_270][turn])
    return im

def panel(w,h,expanded,turn,drag,x,y):
    im=artwork(w,h,expanded,turn,drag)
    if expanded: x,y=.5,.5
    x,y=[(x,y),(y,1-x),(1-x,1-y),(1-y,x)][turn]
    return im,(round(w*x-im.width/2),round(h*y-im.height/2))

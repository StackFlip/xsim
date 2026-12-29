"""Render synthetic control frames for the text entry path at all four angles."""
from fast_paint import render,spin
from PIL import Image
w,h=1170,2532
state={'opened':True,'tools':{'page':'url','text':'','notice':'','editing':True,'rows':['1234567890','qwertyuiop','asdfghjkl:','zxcvbnm./-'],'symbols':False}}
for turn in range(4):
    state['turn']=turn
    base,(x,y)=render(w,h,state)
    field,(fx,fy)=render(w,h,{'turn':turn,'input':'https://example.org/account'})
    assert 0 <= fx-x <= base.width-field.width and 0 <= fy-y <= base.height-field.height
    base.paste(field,(fx-x,fy-y))
    im=spin(base,(4-turn)%4)
    if not turn:
        expected=im.tobytes()
        im.thumbnail((360,360))
        im.save('check-field.png')
    else:assert im.tobytes()==expected
print("Keyboard field aligned across all rotations")

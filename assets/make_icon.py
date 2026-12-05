"""產生 hoSee 的程式圖示：assets/hosee.ico（多尺寸，嵌進 exe）與 assets/icon.png（視窗用）。
執行：python assets/make_icon.py（要 Pillow）"""
from pathlib import Path
from PIL import Image, ImageDraw, ImageFilter

S = 1024  # 先畫大圖再縮，邊緣才平滑
OUT = Path(__file__).parent


def lerp(a, b, t):
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))


def make() -> Image.Image:
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    # 圓角方形底，左上青藍到右下靛紫的漸層
    grad = Image.new("RGBA", (S, S))
    top, bottom = (38, 166, 214), (92, 72, 214)
    gp = grad.load()
    for y in range(S):
        for x in range(S):
            gp[x, y] = lerp(top, bottom, (x + y) / (2 * S)) + (255,)
    mask = Image.new("L", (S, S), 0)
    m = 72
    ImageDraw.Draw(mask).rounded_rectangle([m, m, S - m, S - m], radius=200, fill=255)
    img.paste(grad, (0, 0), mask)

    d = ImageDraw.Draw(img)
    # 照片：白色相框裡有太陽和山
    fx0, fy0, fx1, fy1 = 232, 272, 792, 752
    d.rounded_rectangle([fx0, fy0, fx1, fy1], radius=56, fill=(255, 255, 255, 255))
    ix0, iy0, ix1, iy1 = fx0 + 40, fy0 + 40, fx1 - 40, fy1 - 40
    inner = Image.new("RGBA", (ix1 - ix0, iy1 - iy0), (255, 244, 214, 255))
    di = ImageDraw.Draw(inner)
    w, h = inner.size
    di.ellipse([w * 0.62, h * 0.12, w * 0.86, h * 0.36], fill=(255, 183, 77, 255))
    di.polygon([(0, h), (w * 0.34, h * 0.42), (w * 0.62, h), ], fill=(56, 142, 120, 255))
    di.polygon([(w * 0.30, h), (w * 0.66, h * 0.52), (w, h * 0.86), (w, h)], fill=(38, 110, 96, 255))
    imask = Image.new("L", inner.size, 0)
    ImageDraw.Draw(imask).rounded_rectangle([0, 0, w - 1, h - 1], radius=24, fill=255)
    img.paste(inner, (ix0, iy0), imask)

    # 右下角放大鏡（see）：帶陰影的圓環＋握把
    shadow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ds = ImageDraw.Draw(shadow)
    cx, cy, r = 690, 650, 150
    ds.ellipse([cx - r - 18, cy - r - 18 + 14, cx + r + 18, cy + r + 18 + 14], fill=(20, 20, 60, 110))
    ds.line([(cx + r * 0.7, cy + r * 0.7 + 14), (cx + r * 1.55, cy + r * 1.55 + 14)], fill=(20, 20, 60, 110), width=86)
    shadow = shadow.filter(ImageFilter.GaussianBlur(14))
    img.alpha_composite(shadow)
    d = ImageDraw.Draw(img)
    d.line([(cx + r * 0.7, cy + r * 0.7), (cx + r * 1.5, cy + r * 1.5)], fill=(255, 255, 255, 255), width=78)
    d.ellipse([cx - r - 30, cy - r - 30, cx + r + 30, cy + r + 30], fill=(255, 255, 255, 255))
    d.ellipse([cx - r + 8, cy - r + 8, cx + r - 8, cy + r - 8], fill=(225, 240, 255, 235))
    d.arc([cx - r + 34, cy - r + 34, cx + r - 34, cy + r - 34], start=200, end=260, fill=(255, 255, 255, 255), width=22)
    # 握把超出底板的部分裁掉
    clip = Image.new("L", (S, S), 0)
    ImageDraw.Draw(clip).rounded_rectangle([m, m, S - m, S - m], radius=200, fill=255)
    out = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    out.paste(img, (0, 0), clip)
    return out


if __name__ == "__main__":
    big = make()
    big.resize((256, 256), Image.LANCZOS).save(OUT / "icon.png")
    big.resize((256, 256), Image.LANCZOS).save(
        OUT / "hosee.ico", sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
    )
    print("已產生", OUT / "hosee.ico", OUT / "icon.png")

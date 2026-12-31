#import "Basic";

// Channel limits
low, high :: 0, 255;
midpoint : u8 : 128;
Channel :: enum { Red; Green; Blue; }
Pixel :: struct {
    intensity: u8;
}
Value :: union {
    pixel: Pixel;
    raw: u8;
}

read_byte :: (offset: int) #foreign driver "read_byte";
label :: "pixel\n";
legend :: #string KEY
Color key: "red
KEY;

/* Color /* in the palette */ to display as r / g. */
intensity :: (p: Pixel) -> u8 {
    return p.intensity;
}

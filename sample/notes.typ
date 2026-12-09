#set page(paper: "a4", fill: none)
#set text(size: 12pt)
= Lecture Notes
#lorem(80)
$ integral_0^1 x^2 dif x = 1/3 $
#text(red)[Red text], #text(blue)[blue text], #highlight[highlighted].
#for i in range(1, 6) [
  #pagebreak()
  = Section #i
  #lorem(200)
  $ sum_(k=1)^n k = (n(n+1))/2 $
]

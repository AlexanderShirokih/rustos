// Заполнение по контракту `memset` без невыровненных обращений.

    // Байт заполнения в каждом байте слова.
    and x1, x1, #0xff
    mov x4, #0x0101010101010101
    mul x1, x1, x4
    mov x5, x0
    // Байты до границы слова.
1:
    cbz x2, 9f
    tst x5, #7
    b.eq 2f
    strb w1, [x5], #1
    sub x2, x2, #1
    b 1b
2:
    cmp x2, #8
    b.lo 3f
    str x1, [x5], #8
    sub x2, x2, #8
    b 2b
3:
    cbz x2, 9f
    strb w1, [x5], #1
    sub x2, x2, #1
    b 3b
9:
    ret

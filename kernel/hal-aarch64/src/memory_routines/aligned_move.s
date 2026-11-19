// Копия с перекрытием диапазонов по контракту `memmove` без невыровненных обращений. Диапазоны
// с одинаковым остатком адреса по модулю 8 копируются словами, остальные байтами.

    // Приёмник лежит внутри источника выше его начала, и копия идёт с конца.
    sub x4, x0, x1
    cmp x4, x2
    b.lo 5f
    mov x5, x0
    eor x6, x0, x1
    tst x6, #7
    b.ne 3f
    // Байты до границы слова.
1:
    cbz x2, 9f
    tst x5, #7
    b.eq 2f
    ldrb w7, [x1], #1
    strb w7, [x5], #1
    sub x2, x2, #1
    b 1b
2:
    cmp x2, #8
    b.lo 3f
    ldr x7, [x1], #8
    str x7, [x5], #8
    sub x2, x2, #8
    b 2b
3:
    cbz x2, 9f
    ldrb w7, [x1], #1
    strb w7, [x5], #1
    sub x2, x2, #1
    b 3b
5:
    add x5, x0, x2
    add x1, x1, x2
    eor x6, x5, x1
    tst x6, #7
    b.ne 8f
    // Байты от конца до границы слова.
6:
    cbz x2, 9f
    tst x5, #7
    b.eq 7f
    ldrb w7, [x1, #-1]!
    strb w7, [x5, #-1]!
    sub x2, x2, #1
    b 6b
7:
    cmp x2, #8
    b.lo 8f
    ldr x7, [x1, #-8]!
    str x7, [x5, #-8]!
    sub x2, x2, #8
    b 7b
8:
    cbz x2, 9f
    ldrb w7, [x1, #-1]!
    strb w7, [x5, #-1]!
    sub x2, x2, #1
    b 8b
9:
    ret

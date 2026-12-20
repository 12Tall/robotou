package com.termux.view;

import org.junit.Test;
import static org.junit.Assert.*;

public class PromptChoiceTest {
    @Test public void onlyVisibleShortcuts(){
        assertEquals("1",PromptChoice.key("❯ 1. Allow once",7));
        assertEquals("n",PromptChoice.key("Proceed? [Y/n]",12));
        assertEquals("y",PromptChoice.key("允许 [Y/n]",6));
        assertEquals("2",PromptChoice.key("2) 拒绝",5));
        assertEquals("y",PromptChoice.key("Yes (y)  No (n)",2));
        assertEquals("n",PromptChoice.key("Yes (y)  No (n)",10));
        assertEquals("2",PromptChoice.key("1. Yes   2. No",13));
        assertEquals("n",PromptChoice.key("[y] Allow   [n] Deny",17));
        assertNull(PromptChoice.key("Allow",2));
        assertNull(PromptChoice.key("1.234",2));
        assertNull(PromptChoice.key("1. Allow",20));
    }
}

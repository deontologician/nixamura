; ModuleID = 'src/hold.c'
source_filename = "src/hold.c"
target datalayout = "e-m:e-p270:32:32-p271:32:32-p272:64:64-i64:64-i128:128-f80:128-n8:16:32:64-S128"
target triple = "x86_64-unknown-linux-musl"

@view = internal unnamed_addr global i8 0, align 1
@held = internal unnamed_addr global i32 0, align 4

; Function Attrs: nounwind
define dso_local void @mix.hold.begin() local_unnamed_addr #0 {
  %1 = alloca i64, align 8
  %2 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %1) #2
  store i64 65536, ptr %1, align 8, !tbaa !2
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %2) #2
  store i64 0, ptr %2, align 8, !tbaa !2
  %3 = load i32, ptr @held, align 4, !tbaa !6
  %4 = icmp eq i32 %3, 0
  br i1 %4, label %13, label %5

5:                                                ; preds = %0
  %6 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #2, !srcloc !8
  %7 = trunc i64 %6 to i32
  %8 = icmp eq i32 %3, %7
  br i1 %8, label %10, label %9

9:                                                ; preds = %5
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %13

10:                                               ; preds = %5
  %11 = load i32, ptr @held, align 4, !tbaa !6
  %12 = icmp eq i32 %11, 0
  br i1 %12, label %13, label %25

13:                                               ; preds = %0, %9, %10
  %14 = ptrtoint ptr %1 to i64
  %15 = ptrtoint ptr %2 to i64
  %16 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 0, i64 %14, i64 %15, i64 8) #2, !srcloc !8
  %17 = icmp eq i64 %16, 0
  br i1 %17, label %18, label %25

18:                                               ; preds = %13
  %19 = load i64, ptr %2, align 8, !tbaa !2
  %20 = lshr i64 %19, 16
  %21 = trunc i64 %20 to i8
  %22 = and i8 %21, 1
  store i8 %22, ptr @view, align 1, !tbaa !9
  %23 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #2, !srcloc !8
  %24 = trunc i64 %23 to i32
  store i32 %24, ptr @held, align 4, !tbaa !6
  br label %25

25:                                               ; preds = %13, %10, %18
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %2) #2
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %1) #2
  ret void
}

; Function Attrs: mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite)
declare void @llvm.lifetime.start.p0(i64 immarg, ptr captures(none)) #1

; Function Attrs: mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite)
declare void @llvm.lifetime.end.p0(i64 immarg, ptr captures(none)) #1

; Function Attrs: nounwind
define dso_local void @mix.hold.end() local_unnamed_addr #0 {
  %1 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %1) #2
  store i64 65536, ptr %1, align 8, !tbaa !2
  %2 = load i32, ptr @held, align 4, !tbaa !6
  %3 = icmp eq i32 %2, 0
  br i1 %3, label %18, label %4

4:                                                ; preds = %0
  %5 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #2, !srcloc !8
  %6 = trunc i64 %5 to i32
  %7 = icmp eq i32 %2, %6
  br i1 %7, label %9, label %8

8:                                                ; preds = %4
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %18

9:                                                ; preds = %4
  %10 = load i32, ptr @held, align 4, !tbaa !6
  %11 = icmp eq i32 %10, 0
  br i1 %11, label %18, label %12

12:                                               ; preds = %9
  store i32 0, ptr @held, align 4, !tbaa !6
  %13 = load i8, ptr @view, align 1, !tbaa !9
  %14 = icmp eq i8 %13, 0
  br i1 %14, label %15, label %18

15:                                               ; preds = %12
  %16 = ptrtoint ptr %1 to i64
  %17 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 1, i64 %16, i64 0, i64 8) #2, !srcloc !8
  br label %18

18:                                               ; preds = %0, %8, %12, %15, %9
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %1) #2
  ret void
}

; Function Attrs: nounwind
define dso_local i64 @mix.hold.sigprocmask(i64 noundef %0, ptr noundef %1, ptr noundef %2, i64 noundef %3) local_unnamed_addr #0 {
  %5 = alloca i64, align 8
  call void @llvm.lifetime.start.p0(i64 8, ptr nonnull %5) #2
  %6 = load i32, ptr @held, align 4, !tbaa !6
  %7 = icmp eq i32 %6, 0
  br i1 %7, label %20, label %8

8:                                                ; preds = %4
  %9 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 39, i64 0, i64 0, i64 0, i64 0) #2, !srcloc !8
  %10 = trunc i64 %9 to i32
  %11 = icmp eq i32 %6, %10
  br i1 %11, label %13, label %12

12:                                               ; preds = %8
  store i32 0, ptr @held, align 4, !tbaa !6
  br label %20

13:                                               ; preds = %8
  %14 = load i32, ptr @held, align 4, !tbaa !6
  %15 = icmp eq i32 %14, 0
  %16 = icmp ne i64 %3, 8
  %17 = or i1 %16, %15
  %18 = icmp ugt i64 %0, 2
  %19 = or i1 %18, %17
  br i1 %19, label %20, label %24

20:                                               ; preds = %4, %12, %13
  %21 = ptrtoint ptr %1 to i64
  %22 = ptrtoint ptr %2 to i64
  %23 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 %21, i64 %22, i64 %3) #2, !srcloc !8
  br label %70

24:                                               ; preds = %13
  %25 = icmp eq ptr %1, null
  br i1 %25, label %32, label %26

26:                                               ; preds = %24
  %27 = load i64, ptr %1, align 8, !tbaa !2
  store i64 %27, ptr %5, align 8, !tbaa !2
  switch i64 %0, label %38 [
    i64 1, label %28
    i64 2, label %30
  ]

28:                                               ; preds = %26
  %29 = and i64 %27, -65537
  br label %36

30:                                               ; preds = %26
  %31 = or i64 %27, 65536
  br label %36

32:                                               ; preds = %24
  %33 = ptrtoint ptr %2 to i64
  %34 = tail call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 0, i64 %33, i64 8) #2, !srcloc !8
  %35 = icmp eq i64 %34, 0
  br i1 %35, label %43, label %70

36:                                               ; preds = %30, %28
  %37 = phi i64 [ %29, %28 ], [ %31, %30 ]
  store i64 %37, ptr %5, align 8, !tbaa !2
  br label %38

38:                                               ; preds = %36, %26
  %39 = ptrtoint ptr %5 to i64
  %40 = ptrtoint ptr %2 to i64
  %41 = call i64 asm sideeffect "syscall", "={ax},{ax},{di},{si},{dx},{r10},~{rcx},~{r11},~{memory},~{dirflag},~{fpsr},~{flags}"(i64 14, i64 %0, i64 %39, i64 %40, i64 8) #2, !srcloc !8
  %42 = icmp eq i64 %41, 0
  br i1 %42, label %45, label %70

43:                                               ; preds = %32
  %44 = load i8, ptr @view, align 1, !tbaa !9
  br label %61

45:                                               ; preds = %38
  %46 = load i8, ptr @view, align 1, !tbaa !9
  %47 = load i64, ptr %1, align 8, !tbaa !2
  switch i64 %0, label %60 [
    i64 0, label %48
    i64 1, label %52
    i64 2, label %56
  ]

48:                                               ; preds = %45
  %49 = and i64 %47, 65536
  %50 = icmp eq i64 %49, 0
  br i1 %50, label %61, label %51

51:                                               ; preds = %48
  store i8 1, ptr @view, align 1, !tbaa !9
  br label %61

52:                                               ; preds = %45
  %53 = and i64 %47, 65536
  %54 = icmp eq i64 %53, 0
  br i1 %54, label %61, label %55

55:                                               ; preds = %52
  store i8 0, ptr @view, align 1, !tbaa !9
  br label %61

56:                                               ; preds = %45
  %57 = lshr i64 %47, 16
  %58 = trunc i64 %57 to i8
  %59 = and i8 %58, 1
  store i8 %59, ptr @view, align 1, !tbaa !9
  br label %61

60:                                               ; preds = %45
  unreachable

61:                                               ; preds = %43, %52, %48, %51, %56, %55
  %62 = phi i8 [ %46, %51 ], [ %46, %56 ], [ %46, %55 ], [ %44, %43 ], [ %46, %48 ], [ %46, %52 ]
  %63 = icmp eq ptr %2, null
  br i1 %63, label %70, label %64

64:                                               ; preds = %61
  %65 = icmp eq i8 %62, 0
  %66 = load i64, ptr %2, align 8, !tbaa !2
  %67 = and i64 %66, -65537
  %68 = select i1 %65, i64 0, i64 65536
  %69 = or disjoint i64 %67, %68
  store i64 %69, ptr %2, align 8, !tbaa !2
  br label %70

70:                                               ; preds = %38, %61, %64, %32, %20
  %71 = phi i64 [ %23, %20 ], [ %34, %32 ], [ 0, %64 ], [ 0, %61 ], [ %41, %38 ]
  call void @llvm.lifetime.end.p0(i64 8, ptr nonnull %5) #2
  ret i64 %71
}

attributes #0 = { nounwind "min-legal-vector-width"="0" "no-builtins" "no-trapping-math"="true" "stack-protector-buffer-size"="8" "target-cpu"="x86-64" "target-features"="+cmov,+cx8,+fxsr,+mmx,+sse,+sse2,+x87" "tune-cpu"="generic" }
attributes #1 = { mustprogress nocallback nofree nosync nounwind willreturn memory(argmem: readwrite) }
attributes #2 = { nounwind }

!llvm.module.flags = !{!0}
!llvm.ident = !{!1}

!0 = !{i32 1, !"wchar_size", i32 4}
!1 = !{!"clang version 21.1.7"}
!2 = !{!3, !3, i64 0}
!3 = !{!"long", !4, i64 0}
!4 = !{!"omnipotent char", !5, i64 0}
!5 = !{!"Simple C/C++ TBAA"}
!6 = !{!7, !7, i64 0}
!7 = !{!"int", !4, i64 0}
!8 = !{i64 1044}
!9 = !{!4, !4, i64 0}
